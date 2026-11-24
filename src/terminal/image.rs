//! The images a pane shows, as plain data: where each is placed, and its
//! pixels. The server copies pixels out of libghostty's storage once per
//! version of an image, and only while a placement shows it.

use std::collections::HashMap;
use std::sync::Arc;

use libghostty_vt::error::Result;
use libghostty_vt::kitty::graphics::{self, ImageFormat};
use libghostty_vt::render::{self, ImageIterator, ImageProtocol, Snapshot};
use serde::{Deserialize, Serialize};

/// Bytes of images one terminal keeps, as Kitty's own default.
pub(super) const STORAGE_LIMIT: u64 = 320 << 20;

/// An image of a pane's storage, at one version of its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImageKey {
    pub id: u32,
    pub generation: u64,
}

/// Where an image goes among the cells, from the bottom up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Layer {
    BelowBackground,
    BelowText,
    AboveText,
}

/// One rectangle of an image on screen, in device pixels from the pane's
/// top-left corner. It may start above or left of the pane, or end past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub key: ImageKey,
    pub layer: Layer,
    /// Orders placements within a layer, lowest first.
    pub z: i32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The part of the image drawn, in image pixels: x, y, width, height.
    pub source: [u32; 4],
}

/// Decoded pixels, RGBA with eight bits a channel.
#[derive(PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({}x{})", self.width, self.height)
    }
}

/// The placements `snapshot` shows, in drawing order: by layer, then z.
pub(super) fn placements(
    snapshot: &Snapshot<'static, '_>,
    images: &mut ImageIterator<'static>,
    cell: (u32, u32),
) -> Result<Vec<Placement>> {
    let mut placements = Vec::new();
    let mut iteration = images.update(snapshot)?;
    while let Some(image) = iteration.next() {
        let Ok(ImageProtocol::Kitty) = image.protocol() else { continue };
        let layer = match image.layer()? {
            render::ImageLayer::BelowBackground => Layer::BelowBackground,
            render::ImageLayer::BelowText => Layer::BelowText,
            render::ImageLayer::AboveText => Layer::AboveText,
        };
        let at = |cells: i32, size: u32, offset: u32| i64::from(cells) * i64::from(size) + i64::from(offset);
        let x = at(image.viewport_col()?, cell.0, image.cell_offset_x()?);
        let y = at(image.viewport_row()?, cell.1, image.cell_offset_y()?);
        placements.push(Placement {
            key: ImageKey { id: image.image_id()?, generation: image.image_generation()? },
            layer,
            z: image.z()?,
            x: i32::try_from(x).unwrap_or(i32::MIN),
            y: i32::try_from(y).unwrap_or(i32::MIN),
            width: image.pixel_width()?,
            height: image.pixel_height()?,
            source: [image.source_x()?, image.source_y()?, image.source_width()?, image.source_height()?],
        });
    }
    placements.sort_by_key(|p| (p.layer, p.z));
    Ok(placements)
}

/// Keeps in `pixels` exactly the images `placements` shows, copying from
/// `vt`'s storage the ones it lacks.
pub(super) fn load(
    pixels: &mut HashMap<ImageKey, Arc<Pixels>>,
    placements: &[Placement],
    vt: &libghostty_vt::Terminal<'static, 'static>,
) {
    pixels.retain(|key, _| placements.iter().any(|p| p.key == *key));
    let mut missing: Vec<ImageKey> = placements.iter().map(|p| p.key).filter(|key| !pixels.contains_key(key)).collect();
    if missing.is_empty() {
        return;
    }
    missing.sort_unstable();
    missing.dedup();
    let graphics = match vt.kitty_graphics() {
        Ok(Some(graphics)) => graphics,
        Ok(None) => return,
        Err(err) => {
            log::warn!("reading the image storage failed: {err}");
            return;
        }
    };
    for key in missing {
        // Another version of it is stored now: the next capture places that.
        let Some(image) = graphics.image(key.id).filter(|image| image.generation().ok() == Some(key.generation)) else {
            continue;
        };
        match rgba(&image) {
            Ok(Some(decoded)) => {
                pixels.insert(key, Arc::new(decoded));
            }
            Ok(None) => {}
            Err(err) => log::warn!("reading image {} failed: {err}", key.id),
        }
    }
}

/// `image`'s pixels as RGBA, `None` while they are still arriving.
fn rgba(image: &graphics::Image<'_>) -> Result<Option<Pixels>> {
    let (width, height) = (image.width()?, image.height()?);
    let Some(data) = image.data()? else { return Ok(None) };
    let rgba = match image.format()? {
        ImageFormat::Rgba => data.to_vec(),
        ImageFormat::Rgb => data.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, u8::MAX]).collect(),
        ImageFormat::GrayAlpha => data.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        ImageFormat::Gray => data.iter().flat_map(|&g| [g, g, g, u8::MAX]).collect(),
        // Stored decoded, so never seen here.
        _ => return Ok(None),
    };
    Ok(Some(Pixels { width, height, rgba }))
}
