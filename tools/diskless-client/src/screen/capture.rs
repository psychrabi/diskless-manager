//! Copies what the display controller is showing.
//!
//! The kernel lets a privileged process look up the buffers on screen, whichever
//! program drew them: the sign-in screen, a Wayland or X11 desktop, or the text
//! console. Nothing on the desktop has to cooperate.

use super::gl::Renderer;
use anyhow::{bail, ensure, Context, Result};
use drm::buffer::{DrmFourcc, DrmModifier};
use drm::control::{crtc, framebuffer, Device as ControlDevice, ResourceHandle};
use drm::{ClientCapability, Device};
use rustix::mm::{MapFlags, ProtFlags};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

/// One picture, as rows of RGBA pixels without padding.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Frame {
    pub fn blank(width: u32, height: u32) -> Self {
        let pixels = [0, 0, 0, 255].repeat(width as usize * height as usize);
        Self {
            width,
            height,
            pixels,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub struct BufferPlane {
    pub file: OwnedFd,
    pub offset: u32,
    pub pitch: u32,
}

/// A buffer the display controller combines into the picture.
pub struct Layer {
    pub size: (u32, u32),
    pub format: DrmFourcc,
    pub modifier: Option<DrmModifier>,
    pub planes: Vec<BufferPlane>,
    /// The part of the buffer shown, and where on the screen.
    pub source: Rect,
    pub target: Rect,
}

struct Card {
    file: File,
    path: PathBuf,
}

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}
impl Device for Card {}
impl ControlDevice for Card {}

impl Card {
    fn open(path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::CLOEXEC.bits() as i32)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        let card = Self { file, path };
        // The first process to open a card becomes its owner, which would keep
        // a desktop that starts later from using it. Refused when not owner.
        let _ = card.release_master_lock();
        card.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        // Exposes plane positions. Older drivers lack it, and virtual machines
        // additionally hide their cursor unless asked.
        let _ = card.set_client_capability(ClientCapability::Atomic, true);
        let _ = card.set_client_capability(ClientCapability::CursorPlaneHotspot, true);
        Ok(card)
    }

    /// The first screen that is on: its controller and size.
    fn screen(&self) -> Result<Option<(crtc::Info, (u32, u32))>> {
        for handle in self.resource_handles()?.crtcs() {
            let info = self.get_crtc(*handle)?;
            if let Some(mode) = info.mode() {
                let (width, height) = mode.size();
                return Ok(Some((info, (width.into(), height.into()))));
            }
        }
        Ok(None)
    }

    fn values<T: ResourceHandle>(&self, handle: T) -> Result<HashMap<String, u64>> {
        self.get_properties(handle)?
            .iter()
            .map(|(property, value)| {
                let info = self.get_property(*property)?;
                Ok((info.name().to_string_lossy().into_owned(), *value))
            })
            .collect()
    }

    /// Layers of the screen, bottom to top.
    fn layers(&self, crtc: &crtc::Info, size: (u32, u32)) -> Result<Vec<Layer>> {
        let mut layers = Vec::new();
        for handle in self.plane_handles()? {
            let plane = self.get_plane(handle)?;
            let (Some(shown_on), Some(buffer)) = (plane.crtc(), plane.framebuffer()) else {
                continue;
            };
            if shown_on != crtc.handle() {
                continue;
            }
            let values = self.values(handle)?;
            let kind = values.get("type").copied().unwrap_or_default();
            // DRM numbers the kinds overlay 0, primary 1 and cursor 2.
            let order = match kind {
                1 => 0,
                0 => 1,
                _ => 2,
            };
            let Some(mut layer) = self.layer(buffer)? else {
                continue;
            };
            place(&mut layer, &values, crtc.position(), size);
            layers.push((order, layer));
        }
        layers.sort_by_key(|(order, _)| *order);
        ensure!(
            layers.first().is_some_and(|(order, _)| *order == 0),
            "the display controller shows no picture"
        );
        Ok(layers.into_iter().map(|(_, layer)| layer).collect())
    }

    /// `None` when the buffer was replaced since it was looked up.
    fn layer(&self, handle: framebuffer::Handle) -> Result<Option<Layer>> {
        let Ok(info) = self.get_planar_framebuffer(handle) else {
            return Ok(None);
        };
        let buffers = info.buffers();
        let mut planes = Vec::new();
        let mut failure = None;
        for (index, buffer) in buffers.iter().enumerate() {
            let Some(buffer) = buffer else { break };
            match self.buffer_to_prime_fd(*buffer, rustix::fs::OFlags::CLOEXEC.bits()) {
                Ok(file) => planes.push(BufferPlane {
                    file,
                    offset: info.offsets()[index],
                    pitch: info.pitches()[index],
                }),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        // Looking a buffer up takes a reference that would keep it allocated.
        let mut taken: Vec<_> = buffers.iter().flatten().copied().collect();
        taken.sort_unstable_by_key(|buffer| u32::from(*buffer));
        taken.dedup();
        for buffer in taken {
            self.close_buffer(buffer)?;
        }
        if let Some(error) = failure {
            return Err(error).context("could not share the display buffer");
        }
        // Without CAP_SYS_ADMIN the kernel leaves the buffers out.
        ensure!(
            !planes.is_empty(),
            "reading the screen needs administrator rights"
        );
        let full = Rect {
            x: 0.0,
            y: 0.0,
            width: info.size().0 as f32,
            height: info.size().1 as f32,
        };
        Ok(Some(Layer {
            size: info.size(),
            format: info.pixel_format(),
            modifier: info.modifier(),
            planes,
            source: full,
            target: full,
        }))
    }
}

/// Set the shown part and position from the plane's properties. Drivers without
/// them only have a primary plane, which shows the controller's part of a
/// buffer that may span several screens.
fn place(
    layer: &mut Layer,
    values: &HashMap<String, u64>,
    crtc_position: (u32, u32),
    size: (u32, u32),
) {
    let value = |name: &str| values.get(name).copied();
    if let (Some(width), Some(height)) = (value("CRTC_W"), value("CRTC_H")) {
        // Positions are signed: a cursor can hang over the left or top edge.
        let position = |name| value(name).unwrap_or_default() as i64 as f32;
        let fixed = |name| value(name).unwrap_or_default() as f32 / 65536.0;
        layer.target = Rect {
            x: position("CRTC_X"),
            y: position("CRTC_Y"),
            width: width as f32,
            height: height as f32,
        };
        layer.source = Rect {
            x: fixed("SRC_X"),
            y: fixed("SRC_Y"),
            width: fixed("SRC_W"),
            height: fixed("SRC_H"),
        };
    } else {
        let (width, height) = (size.0 as f32, size.1 as f32);
        layer.target = Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        layer.source = Rect {
            x: crtc_position.0 as f32,
            y: crtc_position.1 as f32,
            width,
            height,
        };
    }
}

/// The display being captured. Reopened after an error, for example when the
/// graphics driver was replaced while the computer started.
pub struct Capture {
    card: Card,
    /// Absent when the image has no driver for this card, as in most virtual
    /// machines; plain buffers can still be read.
    renderer: Option<Renderer>,
}

impl Capture {
    pub fn open() -> Result<Self> {
        let mut problem = None;
        for path in cards()? {
            let found = Card::open(path).and_then(|card| Ok(card.screen()?.map(|_| card)));
            match found {
                Ok(Some(card)) => {
                    let renderer = Renderer::open(&card.path)
                        .inspect_err(|error| {
                            eprintln!("reading the screen without the GPU: {error:#}")
                        })
                        .ok();
                    return Ok(Self { card, renderer });
                }
                Ok(None) => {}
                Err(error) => problem = Some(error),
            }
        }
        Err(problem.unwrap_or_else(|| anyhow::anyhow!("no screen is connected and switched on")))
    }

    pub fn frame(&mut self) -> Result<Frame> {
        let (crtc, size) = self
            .card
            .screen()?
            .context("the screen was switched off or disconnected")?;
        let layers = self.card.layers(&crtc, size)?;
        let pixels = match &mut self.renderer {
            Some(renderer) => match renderer.compose(size, &layers) {
                Ok(pixels) => pixels,
                Err(error) if layers.iter().all(is_linear) => {
                    eprintln!("reading the screen without the GPU: {error:#}");
                    self.renderer = None;
                    compose_linear(size, &layers)?
                }
                Err(error) => return Err(error),
            },
            None => compose_linear(size, &layers)?,
        };
        Ok(Frame {
            width: size.0,
            height: size.1,
            pixels,
        })
    }
}

/// Display adapters, in the kernel's order.
pub fn cards() -> Result<Vec<PathBuf>> {
    let mut cards: Vec<PathBuf> = fs::read_dir("/dev/dri")
        .context("no graphics driver is loaded")?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("card"))
        })
        .collect();
    cards.sort();
    ensure!(!cards.is_empty(), "no graphics driver is loaded");
    Ok(cards)
}

/// Whether rows are stored in order. Drivers that predate modifiers report
/// none; only simple ones get here, because a GPU driver reads its own buffers.
fn is_linear(layer: &Layer) -> bool {
    matches!(
        layer.modifier,
        None | Some(DrmModifier::Linear | DrmModifier::Invalid)
    )
}

/// Combine plain buffers on the CPU, unscaled.
fn compose_linear(size: (u32, u32), layers: &[Layer]) -> Result<Vec<u8>> {
    let mut picture = Frame::blank(size.0, size.1).pixels;
    for (index, layer) in layers.iter().enumerate() {
        ensure!(
            is_linear(layer),
            "this image has no graphics driver that can read the screen's buffer layout"
        );
        let plane = &layer.planes[0];
        let length = plane.offset as usize + plane.pitch as usize * layer.size.1 as usize;
        let map = Mapping::new(&plane.file, length)?;
        blit(
            &mut picture,
            size,
            &map.bytes()[plane.offset as usize..],
            layer,
            index > 0,
        )?;
    }
    Ok(picture)
}

fn blit(
    picture: &mut [u8],
    size: (u32, u32),
    buffer: &[u8],
    layer: &Layer,
    blend: bool,
) -> Result<()> {
    let decode = decoder(layer.format)?;
    let pitch = layer.planes[0].pitch as usize;
    for row in 0..layer.target.height as i64 {
        let y = row + layer.target.y as i64;
        let source_y = row + layer.source.y as i64;
        if !(0..i64::from(size.1)).contains(&y) || source_y >= i64::from(layer.size.1) {
            continue;
        }
        for column in 0..layer.target.width as i64 {
            let x = column + layer.target.x as i64;
            let source_x = column + layer.source.x as i64;
            if !(0..i64::from(size.0)).contains(&x) || source_x >= i64::from(layer.size.0) {
                continue;
            }
            let from = source_y as usize * pitch + source_x as usize * 4;
            let to = (y as usize * size.0 as usize + x as usize) * 4;
            let Some(bytes) = buffer.get(from..from + 4) else {
                bail!("the display buffer is smaller than its description");
            };
            let pixel = decode(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            let below = if blend { 255 - u32::from(pixel[3]) } else { 0 };
            for (channel, value) in picture[to..to + 3].iter_mut().zip(pixel) {
                // Display planes hold colours already multiplied by alpha.
                *channel = (u32::from(value) + u32::from(*channel) * below / 255).min(255) as u8;
            }
        }
    }
    Ok(())
}

/// Turn one stored pixel into RGBA.
fn decoder(format: DrmFourcc) -> Result<fn(u32) -> [u8; 4]> {
    Ok(match format {
        DrmFourcc::Xrgb8888 => |p| [(p >> 16) as u8, (p >> 8) as u8, p as u8, 255],
        DrmFourcc::Argb8888 => |p| [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8],
        DrmFourcc::Xbgr8888 => |p| [p as u8, (p >> 8) as u8, (p >> 16) as u8, 255],
        DrmFourcc::Abgr8888 => |p| [p as u8, (p >> 8) as u8, (p >> 16) as u8, (p >> 24) as u8],
        DrmFourcc::Xrgb2101010 => |p| [(p >> 22) as u8, (p >> 12) as u8, (p >> 2) as u8, 255],
        other => bail!("the screen uses the unsupported pixel format {other}"),
    })
}

/// A read-only view of a display buffer.
struct Mapping {
    address: *mut std::ffi::c_void,
    length: usize,
}

impl Mapping {
    fn new(file: &OwnedFd, length: usize) -> Result<Self> {
        // SAFETY: a new mapping at an address the kernel picks aliases nothing.
        let address = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                length,
                ProtFlags::READ,
                MapFlags::SHARED,
                file,
                0,
            )
        }
        .context("the graphics driver does not let the screen be read")?;
        Ok(Self { address, length })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is readable for `length` bytes until dropped. The
        // desktop may draw meanwhile; any byte value is a valid colour.
        unsafe { std::slice::from_raw_parts(self.address.cast(), self.length) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is the mapping created in `new`, and no view outlives it.
        let _ = unsafe { rustix::mm::munmap(self.address, self.length) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(size: (u32, u32), format: DrmFourcc) -> Layer {
        let full = Rect {
            x: 0.0,
            y: 0.0,
            width: size.0 as f32,
            height: size.1 as f32,
        };
        Layer {
            size,
            format,
            modifier: None,
            planes: vec![BufferPlane {
                file: File::open("/dev/null").unwrap().into(),
                offset: 0,
                pitch: size.0 * 4,
            }],
            source: full,
            target: full,
        }
    }

    #[test]
    fn a_cursor_over_the_edge_is_blended_and_clipped() {
        let mut picture = Frame::blank(2, 2).pixels;
        let desktop = [0x10u8, 0x20, 0x30, 0].repeat(4);
        blit(
            &mut picture,
            (2, 2),
            &desktop,
            &layer((2, 2), DrmFourcc::Xrgb8888),
            false,
        )
        .unwrap();
        assert_eq!(picture, [0x30, 0x20, 0x10, 255].repeat(4));

        let mut cursor = layer((2, 2), DrmFourcc::Argb8888);
        let values = HashMap::from([
            ("CRTC_X".to_owned(), -1i64 as u64),
            ("CRTC_Y".to_owned(), 1),
            ("CRTC_W".to_owned(), 2),
            ("CRTC_H".to_owned(), 2),
            ("SRC_W".to_owned(), 2 << 16),
            ("SRC_H".to_owned(), 2 << 16),
        ]);
        place(&mut cursor, &values, (0, 0), (2, 2));
        // Opaque white, then fully transparent, in each row.
        let pixels = [[255u8; 4], [0; 4], [0; 4], [255; 4]].concat();
        blit(&mut picture, (2, 2), &pixels, &cursor, true).unwrap();
        // Only the cursor's right column is on screen, and it is transparent.
        assert_eq!(picture, [0x30, 0x20, 0x10, 255].repeat(4));

        cursor.target.x = 0.0;
        blit(&mut picture, (2, 2), &pixels, &cursor, true).unwrap();
        assert_eq!(picture[8..12], [255; 4]);
        assert_eq!(picture[12..], [0x30, 0x20, 0x10, 255]);
    }

    #[test]
    fn a_legacy_driver_shows_its_part_of_a_shared_buffer() {
        let mut desktop = layer((3840, 1080), DrmFourcc::Xrgb8888);
        place(&mut desktop, &HashMap::new(), (1920, 0), (1920, 1080));
        assert_eq!((desktop.source.x, desktop.source.width), (1920.0, 1920.0));
        assert_eq!((desktop.target.x, desktop.target.width), (0.0, 1920.0));
    }

    #[test]
    fn a_short_buffer_is_an_error() {
        let result = blit(
            &mut Frame::blank(2, 2).pixels,
            (2, 2),
            &[0; 4],
            &layer((2, 2), DrmFourcc::Xrgb8888),
            false,
        );
        assert!(result.is_err());
    }
}
