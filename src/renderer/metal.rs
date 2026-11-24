use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Instant;

use libghostty_vt::color::Rgb;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CGSize;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLDrawable, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLScissorRect, MTLSize, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer, kCAGravityTopLeft};

use super::atlas::{Atlas, Full, MAX_SIZE};
use super::scene::{Chrome, GlyphInstance, Line, Overlay, RectInstance, Scene};
use crate::font::{Face, Fonts, Metrics, Shaped, Weight};
use crate::mux::PaneId;
use crate::terminal::{Frame, ImageKey, Layer, Pixels};

/// The widest or tallest texture every Apple GPU takes.
const MAX_TEXTURE: u32 = 16384;

pub const PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;

#[derive(Debug)]
pub struct RenderError(String);

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RenderError {}

/// Vertex uniforms; the layout matches `Uniforms` in shaders.metal.
#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    viewport: [f32; 2],
    origin: [f32; 2],
    tint: Tint,
}

/// One image drawn; the layout matches `ImageInstance` in shaders.metal.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct ImageInstance {
    pos: [f32; 2],
    size: [f32; 2],
    /// The part of the texture drawn, in its own 0..1 coordinates.
    uv: [f32; 2],
    uv_size: [f32; 2],
}

type Device = ProtocolObject<dyn MTLDevice>;
type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type Texture = ProtocolObject<dyn MTLTexture>;
type Commands = Retained<ProtocolObject<dyn MTLCommandBuffer>>;

/// Scales a pane's colors in HSV, as WezTerm's `inactive_pane_hsb` does.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tint {
    pub saturation: f32,
    pub brightness: f32,
}

impl Tint {
    pub const NONE: Self = Self { saturation: 1.0, brightness: 1.0 };
}

impl Default for Tint {
    fn default() -> Self {
        Self::NONE
    }
}

/// One pane to draw: its frame, where it goes, and what lies on top.
pub struct PaneDraw<'a> {
    pub id: PaneId,
    pub frame: &'a mut Frame,
    /// Top-left corner in device pixels.
    pub origin: [f32; 2],
    pub overlay: Overlay<'a>,
    pub tint: Tint,
    /// Rows not built by then wait for a later frame, and the frame stays
    /// changed. `None` builds them all.
    pub deadline: Option<Instant>,
    /// Drawn over the pane, untinted, in device pixels from its corner.
    pub rects: Vec<RectInstance>,
    /// Drawn over the other panes and the `rects` of [`Renderer::render`].
    pub floating: bool,
}

pub struct Renderer {
    device: Retained<Device>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    rect_pipeline: Pipeline,
    glyph_pipeline: Pipeline,
    image_pipeline: Pipeline,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    fonts: Fonts,
    atlas: Atlas,
    /// The panes drawn last time. Others are dropped and built from
    /// scratch when they show again.
    scenes: HashMap<PaneId, Scene>,
    /// A texture for each image the panes drawn last time place.
    images: HashMap<(PaneId, ImageKey), Retained<Texture>>,
    chrome: Chrome,
}

impl Renderer {
    pub fn new(fonts: Fonts) -> Result<Self, RenderError> {
        let device = MTLCreateSystemDefaultDevice().ok_or_else(|| err("no Metal device"))?;
        let queue = device.newCommandQueue().ok_or_else(|| err("no command queue"))?;
        let source = NSString::from_str(include_str!("shaders.metal"));
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| err(&format!("shaders: {}", e.localizedDescription())))?;
        let rect_pipeline = pipeline(&device, &library, "rect_vertex", "rect_fragment")?;
        let glyph_pipeline = pipeline(&device, &library, "glyph_vertex", "glyph_fragment")?;
        let image_pipeline = pipeline(&device, &library, "image_vertex", "image_fragment")?;

        let atlas = Atlas::default();
        let texture = atlas_texture(&device, atlas.size()).ok_or_else(|| err("no atlas texture"))?;

        let mut renderer = Self {
            device,
            queue,
            rect_pipeline,
            glyph_pipeline,
            image_pipeline,
            texture,
            fonts,
            atlas,
            scenes: HashMap::new(),
            images: HashMap::new(),
            chrome: Chrome::default(),
        };
        renderer.warm();
        Ok(renderer)
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    pub fn metrics(&self) -> Metrics {
        self.fonts.metrics()
    }

    /// Swaps the fonts, after a change of size or display scale.
    pub fn set_fonts(&mut self, fonts: Fonts) {
        self.fonts = fonts;
        self.atlas.reset();
        self.scenes.clear();
        self.warm();
    }

    /// Draws the tiled panes into `surface` over `clear` (transparent when
    /// `None`), then `rects` (device pixels from the top-left), then the
    /// floating panes in order, then the `chrome` lines, leaving out what
    /// `shown` hides. The surface keeps the
    /// instances, so [`Renderer::redraw`] can draw them again.
    pub fn render(
        &mut self,
        surface: &mut Surface,
        panes: &mut [PaneDraw<'_>],
        rects: &[RectInstance],
        chrome: &[Line],
        clear: Option<Rgb>,
        shown: Shown,
    ) {
        surface.packed = Some(self.prepare(surface.layer.drawableSize(), panes, rects, chrome, clear));
        self.present(surface, shown);
    }

    /// Draws what `surface` showed last again with `shown`, without building
    /// it. Returns false when it has to be rendered instead: nothing was
    /// drawn yet, or the glyph atlas started over since.
    pub fn redraw(&self, surface: &Surface, shown: Shown) -> bool {
        if surface.packed.as_ref().is_none_or(|p| p.atlas != self.atlas.generation()) {
            return false;
        }
        self.present(surface, shown);
        true
    }

    fn present(&self, surface: &Surface, shown: Shown) {
        let Some(packed) = &surface.packed else { return };
        let Some(drawable) = surface.layer.nextDrawable() else {
            log::warn!("no drawable; skipping a frame");
            return;
        };
        match self.encode(&drawable.texture(), packed, shown) {
            Ok(commands) => {
                commands.presentDrawable(ProtocolObject::<dyn MTLDrawable>::from_ref(&*drawable));
                commands.commit();
            }
            Err(e) => log::error!("drawing failed: {e}"),
        }
    }

    /// Builds the instances for a target of `size` pixels and copies them
    /// into one buffer.
    fn prepare(
        &mut self,
        size: CGSize,
        panes: &mut [PaneDraw<'_>],
        rects: &[RectInstance],
        chrome: &[Line],
        clear: Option<Rgb>,
    ) -> Packed {
        // Drawing only the strip says nothing about which panes show.
        if !panes.is_empty() {
            self.scenes.retain(|id, _| panes.iter().any(|p| p.id == *id));
        }
        if self.build(panes, chrome).is_err() {
            log::info!("glyph atlas full; starting over");
            self.atlas.reset();
            self.scenes.values_mut().for_each(Scene::invalidate);
            // Full again in the same frame: what this frame builds does not
            // fit. A frame cut short by its deadline builds little, so it only
            // grows the atlas when that little does not fit.
            while self.build(panes, chrome).is_err() {
                if !self.grow_atlas() {
                    log::warn!("glyph atlas too small for one screen");
                    break;
                }
                self.scenes.values_mut().for_each(Scene::invalidate);
            }
        }
        self.upload_glyphs();
        self.upload_images(panes);

        let viewport = [size.width as f32, size.height as f32];
        let screen = Uniforms { viewport, origin: [0.0, 0.0], tint: Tint::NONE };
        let metrics = self.fonts.metrics();
        let cell = [metrics.cell_width as f32, metrics.cell_height as f32];
        let (scenes, textures) = (&self.scenes, &self.images);
        let pane_batches = |floating: bool| {
            let panes = panes.iter().filter(move |p| p.floating == floating);
            panes
                .filter_map(move |pane| Some(batches_of(scenes.get(&pane.id)?, pane, viewport, cell, textures)))
                .flatten()
        };
        let mut batches: Vec<_> = pane_batches(false).collect();
        batches.push((screen, Zone::Always, Batch::Rects(rects)));
        batches.extend(pane_batches(true));
        batches.extend([
            (screen, Zone::Always, Batch::Rects(&self.chrome.rects)),
            (screen, Zone::Always, Batch::Glyphs(&self.chrome.glyphs)),
        ]);
        pack(&self.device, &batches, clear, self.atlas.generation())
    }

    /// Rasterises the glyphs TUIs draw most, so a burst of output that uses
    /// them only looks them up.
    fn warm(&mut self) {
        let ascii: String = (b'!'..=b'~').map(|b| format!("{} ", char::from(b))).collect();
        let lines: String = ('\u{2500}'..='\u{259f}').map(|c| format!("{c} ")).collect();
        let faces = [Weight::Regular, Weight::Bold, Weight::Faint]
            .into_iter()
            .flat_map(|weight| [false, true].map(|italic| (Face { weight, italic }, ascii.as_str())));
        let glyphs: Vec<Shaped> = faces
            .chain([(Face::default(), lines.as_str())])
            .flat_map(|(face, text)| self.fonts.shape(text, face).to_vec())
            .collect();
        for shaped in glyphs {
            if self.atlas.glyph(&self.fonts, shaped.font, shaped.glyph).is_err() {
                break;
            }
        }
        self.upload_glyphs();
    }

    fn build(&mut self, panes: &mut [PaneDraw<'_>], chrome: &[Line]) -> Result<(), Full> {
        for pane in panes {
            let scene = self.scenes.entry(pane.id).or_default();
            scene.build(pane.frame, &pane.overlay, &self.fonts, &mut self.atlas, pane.deadline)?;
        }
        self.chrome.build(chrome, &self.fonts, &mut self.atlas)
    }

    /// Doubles the atlas, emptied. Returns whether it grew: not past
    /// [`MAX_SIZE`], and only if Metal gave the texture.
    fn grow_atlas(&mut self) -> bool {
        let size = self.atlas.size() * 2;
        if size > MAX_SIZE {
            return false;
        }
        let Some(texture) = atlas_texture(&self.device, size) else {
            log::warn!("no {size}px glyph atlas texture");
            return false;
        };
        log::info!("glyph atlas grown to {size}px");
        self.texture = texture;
        self.atlas.reset_to(size);
        true
    }

    fn upload_glyphs(&mut self) {
        for upload in self.atlas.take_pending() {
            let g = upload.glyph;
            let region = MTLRegion {
                origin: MTLOrigin { x: g.x as usize, y: g.y as usize, z: 0 },
                size: MTLSize { width: g.width as usize, height: g.height as usize, depth: 1 },
            };
            let Some(bytes) = NonNull::new(upload.data.as_ptr().cast_mut().cast::<c_void>()) else { continue };
            // SAFETY: `data` holds `height` rows of `width * 4` bytes, and the
            // region lies inside the texture.
            unsafe {
                self.texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, bytes, g.width as usize * 4)
            };
        }
    }

    /// Makes a texture of each image the panes place that has none, and lets
    /// go of the textures of images they no longer place.
    fn upload_images(&mut self, panes: &[PaneDraw<'_>]) {
        // Drawing only the strip says nothing about which panes show.
        if !panes.is_empty() {
            self.images.retain(|(id, key), _| {
                panes.iter().any(|pane| pane.id == *id && pane.frame.images.iter().any(|p| p.key == *key))
            });
        }
        for pane in panes {
            for key in pane.frame.images.iter().map(|p| p.key) {
                if self.images.contains_key(&(pane.id, key)) {
                    continue;
                }
                let Some(pixels) = pane.frame.pixels.get(&key) else { continue };
                match image_texture(&self.device, pixels) {
                    Some(texture) => {
                        self.images.insert((pane.id, key), texture);
                    }
                    None => log::debug!("no texture for a {pixels:?} image"),
                }
            }
        }
    }

    /// Draws each batch `shown` lets through with its uniforms, in order.
    fn encode(&self, target: &Texture, packed: &Packed, shown: Shown) -> Result<Commands, RenderError> {
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: index 0 always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(target));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        let c = |v: u8| f64::from(v) / 255.0;
        color.setClearColor(match packed.clear {
            Some(rgb) => MTLClearColor { red: c(rgb.r), green: c(rgb.g), blue: c(rgb.b), alpha: 1.0 },
            None => MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 },
        });

        let commands = self.queue.commandBuffer().ok_or_else(|| err("no command buffer"))?;
        let encoder = commands.renderCommandEncoderWithDescriptor(&pass).ok_or_else(|| err("no encoder"))?;
        let whole = MTLScissorRect { x: 0, y: 0, width: target.width(), height: target.height() };
        if let Some(buffer) = &packed.buffer {
            // SAFETY: the uniforms outlive the calls, which copy them; every
            // offset and count describes instances inside `buffer`; the
            // textures live in `packed`, which outlives the encoding.
            unsafe {
                for batch in packed.batches.iter().filter(|b| b.count > 0 && shown.lets(b.zone)) {
                    let uniforms = NonNull::from(&batch.uniforms).cast();
                    encoder.setVertexBytes_length_atIndex(uniforms, size_of::<Uniforms>(), 0);
                    match &batch.kind {
                        Kind::Rects => {
                            encoder.setRenderPipelineState(&self.rect_pipeline);
                            encoder.setScissorRect(whole);
                        }
                        Kind::Glyphs => {
                            encoder.setRenderPipelineState(&self.glyph_pipeline);
                            encoder.setFragmentTexture_atIndex(Some(&self.texture), 0);
                            encoder.setScissorRect(whole);
                        }
                        Kind::Image { texture, clip } => {
                            let Some(clip) = within(*clip, whole) else { continue };
                            encoder.setRenderPipelineState(&self.image_pipeline);
                            encoder.setFragmentTexture_atIndex(Some(texture), 0);
                            encoder.setScissorRect(clip);
                        }
                    }
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), batch.offset, 1);
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        batch.count,
                    );
                }
            }
        }
        encoder.endEncoding();
        Ok(commands)
    }
}

/// A window's layer, and the instances last drawn into it.
pub struct Surface {
    layer: Retained<CAMetalLayer>,
    packed: Option<Packed>,
}

impl Surface {
    pub fn new(device: &Device, scale: f64) -> Self {
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(device));
        layer.setPixelFormat(PIXEL_FORMAT);
        layer.setFramebufferOnly(true);
        layer.setContentsScale(scale);
        // A stale frame during a resize stays put instead of stretching.
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });
        Self { layer, packed: None }
    }

    /// A surface whose layer shows what lies below it wherever nothing is
    /// drawn; render it with no clear color.
    pub fn transparent(device: &Device, scale: f64) -> Self {
        let surface = Self::new(device, scale);
        surface.layer.setOpaque(false);
        surface
    }

    pub fn layer(&self) -> &Retained<CAMetalLayer> {
        &self.layer
    }

    /// What was drawn last has text that blinks.
    pub fn blinks_text(&self) -> bool {
        self.packed.as_ref().is_some_and(|p| p.batches.iter().any(|b| b.zone == Zone::Text && b.count > 0))
    }
}

/// Which zones that blink are in their visible phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub cursor: bool,
    pub text: bool,
}

impl Shown {
    pub const ALL: Self = Self { cursor: true, text: true };

    fn lets(self, zone: Zone) -> bool {
        match zone {
            Zone::Always => true,
            Zone::Cursor => self.cursor,
            Zone::Text => self.text,
        }
    }
}

/// When a batch is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Always,
    /// A blinking cursor, drawn in its visible phase.
    Cursor,
    /// Text that asked to blink (SGR 5 or 6) and its decorations.
    Text,
}

/// Instances copied into one GPU buffer, and where each batch lies in it.
struct Packed {
    /// `None` when there is nothing to draw but the clear color.
    buffer: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    batches: Vec<Placed>,
    clear: Option<Rgb>,
    /// The glyph atlas generation the glyph instances point into.
    atlas: u64,
}

struct Placed {
    uniforms: Uniforms,
    zone: Zone,
    offset: usize,
    count: usize,
    kind: Kind,
}

/// What a batch draws with.
enum Kind {
    Rects,
    Glyphs,
    /// One image, kept to its pane.
    Image {
        texture: Retained<Texture>,
        clip: MTLScissorRect,
    },
}

enum Batch<'a> {
    Rects(&'a [RectInstance]),
    Glyphs(&'a [GlyphInstance]),
    Image { texture: &'a Retained<Texture>, instance: ImageInstance, clip: MTLScissorRect },
}

/// What draws `pane`, in order: images below the cell backgrounds, its
/// scene's backgrounds, images below the text, its text, images above the
/// text, its overlay, then its own rects. Cells are `cell` device pixels.
fn batches_of<'a>(
    s: &'a Scene,
    pane: &'a PaneDraw<'_>,
    viewport: [f32; 2],
    cell: [f32; 2],
    textures: &'a HashMap<(PaneId, ImageKey), Retained<Texture>>,
) -> Vec<(Uniforms, Zone, Batch<'a>)> {
    let uniforms = Uniforms { viewport, origin: pane.origin, tint: pane.tint };
    let overlay = if pane.overlay.cursor_blinks(pane.frame.cursor) { Zone::Cursor } else { Zone::Always };
    let size = [pane.frame.cols as f32 * cell[0], pane.frame.rows.len() as f32 * cell[1]];
    let clip = clip(pane.origin, size, viewport);
    let images = |layer: Layer| {
        pane.frame.images.iter().filter(move |p| p.layer == layer).filter_map(move |p| {
            let texture = textures.get(&(pane.id, p.key))?;
            let (width, height) = (texture.width() as f32, texture.height() as f32);
            let [x, y, w, h] = p.source.map(|v| v as f32);
            let instance = ImageInstance {
                pos: [p.x as f32, p.y as f32],
                size: [p.width as f32, p.height as f32],
                uv: [x / width, y / height],
                uv_size: [w / width, h / height],
            };
            Some((uniforms, Zone::Always, Batch::Image { texture, instance, clip: clip? }))
        })
    };
    let mut batches: Vec<_> = images(Layer::BelowBackground).collect();
    batches.push((uniforms, Zone::Always, Batch::Rects(&s.rects)));
    batches.extend(images(Layer::BelowText));
    batches.extend([
        (uniforms, Zone::Always, Batch::Glyphs(&s.glyphs)),
        (uniforms, Zone::Text, Batch::Rects(&s.blink_rects)),
        (uniforms, Zone::Text, Batch::Glyphs(&s.blink_glyphs)),
    ]);
    batches.extend(images(Layer::AboveText));
    batches.extend([
        (uniforms, overlay, Batch::Rects(&s.overlay_rects)),
        (uniforms, overlay, Batch::Glyphs(&s.overlay_glyphs)),
        (Uniforms { tint: Tint::NONE, ..uniforms }, Zone::Always, Batch::Rects(&pane.rects)),
    ]);
    batches
}

/// The part of a `size` pane at `origin` that lies in the viewport, in whole
/// device pixels; `None` when none does.
fn clip(origin: [f32; 2], size: [f32; 2], viewport: [f32; 2]) -> Option<MTLScissorRect> {
    let [left, top] = [origin[0].max(0.0), origin[1].max(0.0)];
    let right = (origin[0] + size[0]).min(viewport[0]);
    let bottom = (origin[1] + size[1]).min(viewport[1]);
    (right > left && bottom > top).then_some(MTLScissorRect {
        x: left as usize,
        y: top as usize,
        width: (right - left) as usize,
        height: (bottom - top) as usize,
    })
}

/// `clip` cut to `whole`, which a scissor may not leave; `None` when nothing
/// of it is left.
fn within(clip: MTLScissorRect, whole: MTLScissorRect) -> Option<MTLScissorRect> {
    let right = (clip.x + clip.width).min(whole.width);
    let bottom = (clip.y + clip.height).min(whole.height);
    (right > clip.x && bottom > clip.y).then(|| MTLScissorRect {
        width: right - clip.x,
        height: bottom - clip.y,
        ..clip
    })
}

fn pack(device: &Device, batches: &[(Uniforms, Zone, Batch<'_>)], clear: Option<Rgb>, atlas: u64) -> Packed {
    // Buffer offsets must be aligned; 256 suits every Apple GPU.
    const ALIGN: usize = 256;
    let mut bytes = Vec::new();
    let mut placed = Vec::new();
    for (uniforms, zone, batch) in batches {
        let offset = bytes.len().next_multiple_of(ALIGN);
        bytes.resize(offset, 0);
        let (raw, count, kind) = match batch {
            Batch::Rects(r) => (as_bytes(r), r.len(), Kind::Rects),
            Batch::Glyphs(g) => (as_bytes(g), g.len(), Kind::Glyphs),
            Batch::Image { texture, instance, clip } => (
                as_bytes(std::slice::from_ref(instance)),
                1,
                Kind::Image { texture: Retained::clone(texture), clip: *clip },
            ),
        };
        bytes.extend_from_slice(raw);
        placed.push(Placed { uniforms: *uniforms, zone: *zone, offset, count, kind });
    }
    let buffer = NonNull::new(bytes.as_mut_ptr().cast::<c_void>()).filter(|_| !bytes.is_empty()).and_then(|ptr| {
        // SAFETY: `bytes` is valid for its length, which is copied.
        unsafe { device.newBufferWithBytes_length_options(ptr, bytes.len(), MTLResourceOptions::StorageModeShared) }
    });
    Packed { buffer, batches: placed, clear, atlas }
}

fn as_bytes<T: Copy>(items: &[T]) -> &[u8] {
    // SAFETY: instances are `repr(C)` plain data with explicit padding.
    unsafe { std::slice::from_raw_parts(items.as_ptr().cast::<u8>(), std::mem::size_of_val(items)) }
}

fn pipeline(
    device: &Device,
    library: &ProtocolObject<dyn MTLLibrary>,
    vertex: &str,
    fragment: &str,
) -> Result<Pipeline, RenderError> {
    let function = |name: &str| {
        library.newFunctionWithName(&NSString::from_str(name)).ok_or_else(|| err(&format!("no shader {name}")))
    };
    let descriptor = MTLRenderPipelineDescriptor::new();
    let (vertex, fragment) = (function(vertex)?, function(fragment)?);
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    // SAFETY: index 0 always exists.
    let color = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(PIXEL_FORMAT);
    // Premultiplied alpha.
    color.setBlendingEnabled(true);
    color.setSourceRGBBlendFactor(MTLBlendFactor::One);
    color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|e| err(&format!("pipeline: {}", e.localizedDescription())))
}

/// An RGBA glyph atlas texture `size` pixels wide and high.
fn atlas_texture(device: &Device, size: u32) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    // SAFETY: valid format and size.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            size as usize,
            size as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    device.newTextureWithDescriptor(&descriptor)
}

/// A texture holding `pixels`, unless they are too large for one.
fn image_texture(device: &Device, pixels: &Pixels) -> Option<Retained<Texture>> {
    let Pixels { width, height, rgba } = pixels;
    let (width, height) = (*width, *height);
    let row = width as usize * 4;
    if width == 0 || height == 0 || width > MAX_TEXTURE || height > MAX_TEXTURE || rgba.len() < row * height as usize {
        return None;
    }
    // SAFETY: valid format and size.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    let texture = device.newTextureWithDescriptor(&descriptor)?;
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize { width: width as usize, height: height as usize, depth: 1 },
    };
    let bytes = NonNull::new(rgba.as_ptr().cast_mut().cast::<c_void>())?;
    // SAFETY: `rgba` holds `height` rows of `width * 4` bytes, the region is
    // the whole texture, and Metal only reads the bytes.
    unsafe { texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, bytes, row) };
    Some(texture)
}

fn err(message: &str) -> RenderError {
    RenderError(message.to_owned())
}

#[cfg(test)]
mod tests {

    use objc2_metal::MTLStorageMode;

    use super::*;
    use crate::config::Config;
    use crate::terminal::{Cell, CellStyle, Cursor, CursorShape, Geometry, Grapheme, Row, Terminal};

    /// A renderer drawing into a small texture that tests read back.
    struct Offscreen {
        renderer: Renderer,
        target: Retained<Texture>,
    }

    impl Offscreen {
        const SIZE: usize = 8;

        fn new() -> Self {
            let fonts = Fonts::new(&crate::config::Font::default(), 32.0).expect("fonts");
            let renderer = Renderer::new(fonts).expect("renderer");
            // SAFETY: valid format and size.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    PIXEL_FORMAT,
                    Self::SIZE,
                    Self::SIZE,
                    false,
                )
            };
            descriptor.setUsage(MTLTextureUsage::RenderTarget);
            descriptor.setStorageMode(MTLStorageMode::Shared);
            let target = renderer.device.newTextureWithDescriptor(&descriptor).expect("texture");
            Self { renderer, target }
        }

        fn prepare(&mut self, panes: &mut [PaneDraw<'_>]) -> Packed {
            let size = CGSize::new(Self::SIZE as f64, Self::SIZE as f64);
            self.renderer.prepare(size, panes, &[], &[], Some(Rgb { r: 0, g: 0, b: 0 }))
        }

        /// Draws `packed` and reads back its top-left pixel as RGBA.
        fn pixel(&self, packed: &Packed, shown: Shown) -> [u8; 4] {
            let commands = self.renderer.encode(&self.target, packed, shown).expect("drawn");
            commands.commit();
            commands.waitUntilCompleted();
            let mut bgra = [0u8; 4];
            let region =
                MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: 1, height: 1, depth: 1 } };
            let bytes = NonNull::new(bgra.as_mut_ptr().cast::<c_void>()).expect("non-null");
            // SAFETY: one BGRA pixel fits in `bgra`, and the region is inside the texture.
            unsafe { self.target.getBytes_bytesPerRow_fromRegion_mipmapLevel(bytes, 4 * Self::SIZE, region, 0) };
            let [b, g, r, a] = bgra;
            [r, g, b, a]
        }
    }

    /// A blank pane of `background`, two cells wide.
    fn blank_frame(background: Rgb) -> Frame {
        let blank = Cell { text: Grapheme::Empty, fg: background, bg: None, style: CellStyle::default() };
        let mut frame = Frame::default();
        frame.cols = 2;
        frame.rows = vec![Row { cells: vec![blank; 2], dirty: true }];
        frame.background = background;
        frame.foreground = background;
        frame
    }

    fn pane(frame: &mut Frame, tint: Tint) -> PaneDraw<'_> {
        let overlay = Overlay { focused: false, copy_cursor: None, preedit: "" };
        let id = "1".parse().expect("pane id");
        PaneDraw { id, frame, origin: [0.0, 0.0], overlay, tint, deadline: None, rects: Vec::new(), floating: false }
    }

    fn pixel(background: Rgb, tint: Tint) -> [u8; 4] {
        let mut offscreen = Offscreen::new();
        let mut frame = blank_frame(background);
        let packed = offscreen.prepare(&mut [pane(&mut frame, tint)]);
        offscreen.pixel(&packed, Shown::ALL)
    }

    #[test]
    fn a_blinking_cursor_is_left_out_in_its_hidden_phase() {
        let mut offscreen = Offscreen::new();
        let (black, red) = (Rgb { r: 0, g: 0, b: 0 }, Rgb { r: 255, g: 0, b: 0 });
        let mut frame = blank_frame(black);
        let cursor = Cursor { x: 0, y: 0, shape: CursorShape::Block, wide: false, color: Some(red), blinking: true };
        frame.cursor = Some(cursor);
        let mut pane = pane(&mut frame, Tint::NONE);
        pane.overlay.focused = true;
        let packed = offscreen.prepare(&mut [pane]);
        assert_eq!(offscreen.pixel(&packed, Shown::ALL), [255, 0, 0, 255]);
        assert_eq!(offscreen.pixel(&packed, Shown { cursor: false, text: true }), [0, 0, 0, 255]);
    }

    #[test]
    fn a_surface_knows_when_its_text_blinks() {
        let mut offscreen = Offscreen::new();
        let mut frame = blank_frame(Rgb { r: 0, g: 0, b: 0 });
        let mut surface = Surface::new(&offscreen.renderer.device, 1.0);
        surface.packed = Some(offscreen.prepare(&mut [pane(&mut frame, Tint::NONE)]));
        assert!(!surface.blinks_text());
        let cell = &mut frame.rows[0].cells[0];
        cell.text = Grapheme::Char('x');
        cell.style.blink = true;
        frame.rows[0].dirty = true;
        surface.packed = Some(offscreen.prepare(&mut [pane(&mut frame, Tint::NONE)]));
        assert!(surface.blinks_text());
    }

    #[test]
    fn an_untinted_pane_keeps_its_background() {
        assert_eq!(pixel(Rgb { r: 200, g: 40, b: 40 }, Tint::NONE), [200, 40, 40, 255]);
    }

    #[test]
    fn a_tint_scales_saturation_and_brightness() {
        // Saturation 0.5 moves each channel halfway to the largest; brightness
        // 0.5 then halves all three: (200, 120, 120) -> (100, 60, 60).
        let [r, g, b, _] = pixel(Rgb { r: 200, g: 40, b: 40 }, Tint { saturation: 0.5, brightness: 0.5 });
        let near = |got: u8, want: u8| got.abs_diff(want) <= 1;
        assert!(near(r, 100) && near(g, 60) && near(b, 60), "got {r}, {g}, {b}");
    }

    #[test]
    fn budgeted_frames_full_of_new_glyphs_do_not_grow_the_atlas() {
        let mut offscreen = Offscreen::new();
        let (start, generation) = (offscreen.renderer.atlas.size(), offscreen.renderer.atlas.generation());
        let geometry = Geometry { cols: 40, rows: 10, cell_width: 20, cell_height: 40 };
        let mut t = Terminal::new(geometry, &Config::default()).expect("terminal");
        let id = "1".parse().expect("pane id");
        let mut chars = '\u{4e00}'..='\u{9fff}';
        // Each frame redraws the whole screen, and a deadline already passed
        // builds only its top row: 20 new glyphs, 10 000 in all, about twice
        // what a 2048 px atlas holds. No frame is finished.
        for i in 0..500 {
            let top: String = chars.by_ref().take(20).collect();
            t.write(format!("\x1b[H{top}{}", format!("\r\n{i}").repeat(9)).as_bytes());
            let overlay = Overlay { focused: false, copy_cursor: None, preedit: "" };
            let deadline = Some(Instant::now());
            offscreen.prepare(&mut [PaneDraw {
                id,
                frame: &mut t.frame(),
                origin: [0.0, 0.0],
                overlay,
                tint: Tint::NONE,
                deadline,
                rects: Vec::new(),
                floating: false,
            }]);
        }
        assert!(offscreen.renderer.atlas.generation() > generation + 1, "the atlas filled more than once");
        assert_eq!(offscreen.renderer.atlas.size(), start, "one screen fits; the atlas only starts over");
        // Once the flood is over, a frame with no deadline builds the rest.
        let overlay = Overlay { focused: false, copy_cursor: None, preedit: "" };
        let mut frame = t.frame();
        let mut panes = [PaneDraw {
            id,
            frame: &mut frame,
            origin: [0.0, 0.0],
            overlay,
            tint: Tint::NONE,
            deadline: None,
            rects: Vec::new(),
            floating: false,
        }];
        offscreen.prepare(&mut panes);
        assert!(!panes[0].frame.changed, "the screen is complete");
    }

    #[test]
    fn floats_cover_the_tiled_panes_and_the_rects() {
        let mut offscreen = Offscreen::new();
        let (red, blue) = (Rgb { r: 200, g: 0, b: 0 }, Rgb { r: 0, g: 0, b: 200 });
        let (mut under, mut over) = (blank_frame(red), blank_frame(blue));
        let float = PaneDraw { id: "2".parse().expect("pane id"), floating: true, ..pane(&mut over, Tint::NONE) };
        // The float comes first, yet draws last.
        let mut panes = [float, pane(&mut under, Tint::NONE)];
        let green = [RectInstance::new([0.0, 0.0], [4.0, 4.0], [0, 200, 0, 255])];
        let size = CGSize::new(Offscreen::SIZE as f64, Offscreen::SIZE as f64);
        let packed = offscreen.renderer.prepare(size, &mut panes, &green, &[], None);
        assert_eq!(offscreen.pixel(&packed, Shown::ALL), [0, 0, 200, 255]);
    }

    /// A black pane showing a red 2x2 image at `x` in `layer`.
    fn with_image(x: i32, layer: Layer) -> Frame {
        let mut frame = blank_frame(Rgb { r: 0, g: 0, b: 0 });
        let key = ImageKey { id: 1, generation: 1 };
        let red = [200, 0, 0, 255].repeat(4);
        frame.pixels.insert(key, std::sync::Arc::new(Pixels { width: 2, height: 2, rgba: red }));
        let source = [0, 0, 2, 2];
        frame.images = vec![crate::terminal::Placement { key, layer, z: 0, x, y: 0, width: 8, height: 8, source }];
        frame
    }

    #[test]
    fn an_image_shows_in_its_layer() {
        let mut offscreen = Offscreen::new();
        let mut above = with_image(0, Layer::AboveText);
        let packed = offscreen.prepare(&mut [pane(&mut above, Tint::NONE)]);
        assert_eq!(offscreen.pixel(&packed, Shown::ALL), [200, 0, 0, 255]);
        let mut below = with_image(0, Layer::BelowBackground);
        let packed = offscreen.prepare(&mut [pane(&mut below, Tint::NONE)]);
        assert_eq!(offscreen.pixel(&packed, Shown::ALL), [0, 0, 0, 255], "under the pane's background");
    }

    #[test]
    fn an_image_stays_inside_its_pane() {
        let mut offscreen = Offscreen::new();
        let mut frame = with_image(-4, Layer::AboveText);
        let shifted = PaneDraw { origin: [4.0, 0.0], ..pane(&mut frame, Tint::NONE) };
        let size = CGSize::new(Offscreen::SIZE as f64, Offscreen::SIZE as f64);
        let blue = Rgb { r: 0, g: 0, b: 200 };
        let packed = offscreen.renderer.prepare(size, &mut [shifted], &[], &[], Some(blue));
        assert_eq!(offscreen.pixel(&packed, Shown::ALL), [0, 0, 200, 255], "left of the pane");
    }

    #[test]
    fn drawing_the_strip_keeps_the_panes_built() {
        let mut offscreen = Offscreen::new();
        let mut frame = blank_frame(Rgb { r: 0, g: 0, b: 0 });
        let id = pane(&mut frame, Tint::NONE).id;
        offscreen.prepare(&mut [pane(&mut frame, Tint::NONE)]);
        offscreen.prepare(&mut []);
        assert!(offscreen.renderer.scenes.contains_key(&id));
    }
}
