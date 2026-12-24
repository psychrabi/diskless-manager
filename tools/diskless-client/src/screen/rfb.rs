//! The parts of the VNC protocol (RFC 6143) that the browser viewer uses.

use anyhow::{bail, ensure, Context, Result};
use des::cipher::{BlockEncrypt, KeyInit};
use jpeg_encoder::{ColorType, Encoder};
use std::io::{ErrorKind, Read, Write};

const RAW: i32 = 0;
const TIGHT: i32 = 7;
const DESKTOP_SIZE: i32 = -223;
/// QEMU's extension that names the physical key instead of a character.
const EXTENDED_KEYS: i32 = -258;
const TILE: u32 = 64;
/// Tight's own limit on the width of one rectangle.
const MAX_RECTANGLE_WIDTH: u32 = 2048;
const MAX_CLIPBOARD: u32 = 1024 * 1024;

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

/// How the viewer wants pixels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pixels {
    /// Bit positions of red, green and blue, once the viewer chose them.
    shifts: Option<[u8; 3]>,
    /// JPEG quality, when the viewer accepts JPEG.
    jpeg_quality: Option<u8>,
    resizable: bool,
    /// The viewer has yet to be told that extended keys are understood.
    announce_keys: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PixelChange {
    Shifts([u8; 3]),
    Encodings(Vec<i32>),
}

impl PixelChange {
    pub fn apply(self, pixels: &mut Pixels) {
        match self {
            Self::Shifts(shifts) => pixels.shifts = Some(shifts),
            Self::Encodings(encodings) => {
                // Encodings -32 to -23 ask for JPEG quality 0 to 9.
                let level = encodings.iter().find(|code| (-32..=-23).contains(*code));
                pixels.jpeg_quality = level
                    .filter(|_| encodings.contains(&TIGHT))
                    .map(|code| 40 + (code + 32) as u8 * 6);
                pixels.resizable = encodings.contains(&DESKTOP_SIZE);
                pixels.announce_keys = encodings.contains(&EXTENDED_KEYS);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Pixels(PixelChange),
    Update {
        incremental: bool,
    },
    /// `scan_code` is 0 when the viewer only knows the character.
    Key {
        scan_code: u32,
        keysym: u32,
        down: bool,
    },
    Pointer {
        position: (u16, u16),
        buttons: u8,
    },
}

pub struct Rfb<S> {
    stream: S,
}

impl<S: Read + Write> Rfb<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.stream.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn skip(&mut self, count: u64) -> Result<()> {
        let copied = std::io::copy(&mut (&mut self.stream).take(count), &mut std::io::sink())?;
        ensure!(copied == count, "the viewer closed the connection");
        Ok(())
    }

    pub fn authenticate(&mut self, password: &[u8; 8]) -> Result<()> {
        let mut challenge = [0; 16];
        getrandom::getrandom(&mut challenge).context("no random numbers available")?;
        self.stream.write_all(b"RFB 003.008\n")?;
        ensure!(
            &self.read::<12>()? == b"RFB 003.008\n",
            "the viewer speaks another protocol version"
        );
        // One security type: VNC authentication.
        self.stream.write_all(&[1, 2])?;
        ensure!(
            self.read::<1>()? == [2],
            "the viewer refused to authenticate"
        );
        self.stream.write_all(&challenge)?;
        let answer = self.read::<16>()?;
        let expected = response(password, challenge);
        // Compared in full, so timing does not tell how much was right.
        let difference = answer
            .iter()
            .zip(expected)
            .fold(0, |difference, (a, b)| difference | (a ^ b));
        if difference != 0 {
            let reason = b"wrong password";
            self.stream.write_all(&1u32.to_be_bytes())?;
            self.stream
                .write_all(&(reason.len() as u32).to_be_bytes())?;
            self.stream.write_all(reason)?;
            bail!("wrong password");
        }
        self.stream.write_all(&0u32.to_be_bytes())?;
        Ok(())
    }

    /// Finish the handshake: always shared, 32-bit RGB.
    pub fn start(&mut self, size: (u32, u32)) -> Result<()> {
        self.read::<1>()?;
        let name = b"Diskless Client";
        let mut hello = Vec::new();
        hello.extend(screen_size(size)?);
        hello.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        hello.extend((name.len() as u32).to_be_bytes());
        hello.extend(name);
        self.stream.write_all(&hello)?;
        Ok(())
    }

    /// The viewer's next request, or `None` when it disconnected.
    pub fn request(&mut self) -> Result<Option<Request>> {
        loop {
            let mut kind = [0];
            match self.stream.read_exact(&mut kind) {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                    ) =>
                {
                    return Ok(None)
                }
                result => result?,
            }
            return Ok(Some(match kind[0] {
                0 => {
                    let format = self.read::<19>()?;
                    let [bits, _, big_endian, true_color] = format[3..7] else {
                        unreachable!("a four-byte slice")
                    };
                    let shifts = [format[13], format[14], format[15]];
                    ensure!(
                        bits == 32
                            && big_endian == 0
                            && true_color != 0
                            && shifts.iter().all(|shift| *shift <= 24)
                            && format[7..13] == [0, 255, 0, 255, 0, 255],
                        "the viewer wants an unsupported pixel format"
                    );
                    Request::Pixels(PixelChange::Shifts(shifts))
                }
                2 => {
                    let [_, high, low] = self.read::<3>()?;
                    let encodings = (0..u16::from_be_bytes([high, low]))
                        .map(|_| Ok(i32::from_be_bytes(self.read()?)))
                        .collect::<Result<_>>()?;
                    Request::Pixels(PixelChange::Encodings(encodings))
                }
                3 => {
                    let [incremental, ..] = self.read::<9>()?;
                    Request::Update {
                        incremental: incremental != 0,
                    }
                }
                4 => {
                    let [down, _, _, a, b, c, d] = self.read::<7>()?;
                    Request::Key {
                        scan_code: 0,
                        keysym: u32::from_be_bytes([a, b, c, d]),
                        down: down != 0,
                    }
                }
                5 => {
                    let [buttons, xh, xl, yh, yl] = self.read::<5>()?;
                    Request::Pointer {
                        position: (u16::from_be_bytes([xh, xl]), u16::from_be_bytes([yh, yl])),
                        buttons,
                    }
                }
                6 => {
                    // Clipboard text is not shared with the client.
                    let [_, _, _, a, b, c, d] = self.read::<7>()?;
                    let length = u32::from_be_bytes([a, b, c, d]);
                    ensure!(length <= MAX_CLIPBOARD, "the viewer sent too much text");
                    self.skip(length.into())?;
                    continue;
                }
                255 => {
                    let [kind, _, down] = self.read::<3>()?;
                    ensure!(kind == 0, "the viewer sent an unknown extended message");
                    Request::Key {
                        down: down != 0,
                        keysym: u32::from_be_bytes(self.read()?),
                        scan_code: u32::from_be_bytes(self.read()?),
                    }
                }
                other => bail!("the viewer sent an unknown message {other}"),
            }));
        }
    }
}

/// VNC authentication encrypts the challenge with the password as a DES key,
/// using each password byte with its bits reversed.
fn response(password: &[u8; 8], mut challenge: [u8; 16]) -> [u8; 16] {
    let cipher = des::Des::new(&password.map(u8::reverse_bits).into());
    for block in challenge.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(block.into());
    }
    challenge
}

fn screen_size(size: (u32, u32)) -> Result<[u8; 4]> {
    let width = u16::try_from(size.0).context("the screen is too wide")?;
    let height = u16::try_from(size.1).context("the screen is too high")?;
    let ([a, b], [c, d]) = (width.to_be_bytes(), height.to_be_bytes());
    Ok([a, b, c, d])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Area {
    fn header(self, encoding: i32) -> Result<Vec<u8>> {
        let mut header = Vec::with_capacity(12);
        header.extend(screen_size((self.x, self.y))?);
        header.extend(screen_size((self.width, self.height))?);
        header.extend(encoding.to_be_bytes());
        Ok(header)
    }

    fn rows(self, frame: &Frame) -> impl Iterator<Item = &[u8]> {
        (self.y..self.y + self.height).map(move |y| {
            let start = (y as usize * frame.width as usize + self.x as usize) * 4;
            &frame.pixels[start..start + self.width as usize * 4]
        })
    }
}

/// Areas that differ, in tiles merged along each row and then down.
fn changed_areas(known: Option<&Frame>, frame: &Frame) -> Vec<Area> {
    let known = known.filter(|known| (known.width, known.height) == (frame.width, frame.height));
    let mut areas: Vec<Area> = Vec::new();
    for y in (0..frame.height).step_by(TILE as usize) {
        let height = TILE.min(frame.height - y);
        let mut row: Vec<Area> = Vec::new();
        for x in (0..frame.width).step_by(TILE as usize) {
            let tile = Area {
                x,
                y,
                width: TILE.min(frame.width - x),
                height,
            };
            if known.is_some_and(|known| tile.rows(known).eq(tile.rows(frame))) {
                continue;
            }
            match row.last_mut() {
                Some(last)
                    if last.x + last.width == x
                        && last.width + tile.width <= MAX_RECTANGLE_WIDTH =>
                {
                    last.width += tile.width
                }
                _ => row.push(tile),
            }
        }
        for area in row {
            let above = areas.iter_mut().rev().find(|above| {
                (above.x, above.width) == (area.x, area.width)
                    && above.y + above.height == y
                    // Keeps a compressed rectangle below Tight's 4 MiB.
                    && above.height + height <= 512
            });
            match above {
                Some(above) => above.height += height,
                None => areas.push(area),
            }
        }
    }
    areas
}

/// Send what differs from `known`; everything when it is absent. `size` is the
/// screen size the viewer knows.
pub fn send_frame(
    output: &mut impl Write,
    pixels: &Pixels,
    size: &mut (u32, u32),
    known: Option<&Frame>,
    frame: &Frame,
) -> Result<()> {
    let mut rectangles: Vec<Vec<u8>> = Vec::new();
    let whole = Area {
        x: 0,
        y: 0,
        width: frame.width,
        height: frame.height,
    };
    if *size != (frame.width, frame.height) {
        ensure!(
            pixels.resizable,
            "the screen changed size and the viewer cannot follow"
        );
        *size = (frame.width, frame.height);
        rectangles.push(whole.header(DESKTOP_SIZE)?);
    }
    if pixels.announce_keys && known.is_none() {
        rectangles.push(whole.header(EXTENDED_KEYS)?);
    }
    for area in changed_areas(known, frame) {
        rectangles.push(match pixels.jpeg_quality {
            Some(quality) => jpeg(area, frame, quality)?,
            None => raw(area, frame, pixels.shifts.unwrap_or([16, 8, 0]))?,
        });
    }
    let count = u16::try_from(rectangles.len()).context("too many changes")?;
    let [high, low] = count.to_be_bytes();
    output.write_all(&[0, 0, high, low])?;
    for rectangle in rectangles {
        output.write_all(&rectangle)?;
    }
    output.flush()?;
    Ok(())
}

fn jpeg(area: Area, frame: &Frame, quality: u8) -> Result<Vec<u8>> {
    let pixels = area.rows(frame).collect::<Vec<_>>().concat();
    let mut image = Vec::new();
    Encoder::new(&mut image, quality)
        .encode(
            &pixels,
            area.width as u16,
            area.height as u16,
            ColorType::Rgba,
        )
        .context("could not compress the screen")?;
    let mut rectangle = area.header(TIGHT)?;
    rectangle.push(0x90);
    rectangle.extend(compact_length(image.len())?);
    rectangle.extend(image);
    Ok(rectangle)
}

/// Tight's length: seven bits per byte, low bits first, eight in the third.
fn compact_length(length: usize) -> Result<Vec<u8>> {
    ensure!(length < 1 << 22, "a compressed area is too large");
    let [a, b, c] = [length & 0x7f, length >> 7 & 0x7f, length >> 14].map(|part| part as u8);
    Ok(match (b, c) {
        (0, 0) => vec![a],
        (_, 0) => vec![a | 0x80, b],
        _ => vec![a | 0x80, b | 0x80, c],
    })
}

fn raw(area: Area, frame: &Frame, shifts: [u8; 3]) -> Result<Vec<u8>> {
    let mut rectangle = area.header(RAW)?;
    for row in area.rows(frame) {
        for pixel in row.as_chunks::<4>().0 {
            let value = pixel.iter().zip(shifts).fold(0, |value, (channel, shift)| {
                value | u32::from(*channel) << shift
            });
            rectangle.extend(value.to_le_bytes());
        }
    }
    Ok(rectangle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Reads from a script and records what was written.
    struct Script {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buffer)
        }
    }
    impl Write for Script {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.output.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn script(input: &[u8]) -> Rfb<Script> {
        Rfb::new(Script {
            input: Cursor::new(input.to_vec()),
            output: Vec::new(),
        })
    }

    #[test]
    fn the_response_matches_the_published_des_vector() {
        // DES of 4e6f772069732074 with key 0123456789abcdef, twice.
        let key = [0x01u8, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef].map(u8::reverse_bits);
        let block = [0x4e, 0x6f, 0x77, 0x20, 0x69, 0x73, 0x20, 0x74];
        let expected = [0x3f, 0xa4, 0x0e, 0x8a, 0x98, 0x4d, 0x48, 0x15];
        let challenge: [u8; 16] = [block, block].concat().try_into().unwrap();
        assert_eq!(response(&key, challenge).to_vec(), expected.repeat(2));
    }

    #[test]
    fn a_wrong_password_is_refused() {
        let mut input = b"RFB 003.008\n\x02".to_vec();
        input.extend([0; 16]);
        let mut rfb = script(&input);
        let error = rfb.authenticate(b"Abcd1234").unwrap_err();
        assert_eq!(error.to_string(), "wrong password");
        assert!(rfb.stream.output.ends_with(b"wrong password"));
    }

    #[test]
    fn a_viewer_cannot_skip_authentication() {
        let mut rfb = script(b"RFB 003.008\n\x01");
        assert!(rfb.authenticate(b"Abcd1234").is_err());
    }

    #[test]
    fn requests_are_parsed_and_clipboard_text_is_ignored() {
        let mut input = vec![6, 0, 0, 0, 0, 0, 0, 2, b'h', b'i'];
        input.extend([3, 1, 0, 0, 0, 0, 0, 9, 0, 9]);
        input.extend([255, 0, 0, 1, 0, 0, 0, 0x61, 0, 0, 0, 0x1e]);
        input.extend([5, 1, 1, 0, 0, 2]);
        let mut rfb = script(&input);
        let mut next = || rfb.request().unwrap();
        assert_eq!(next(), Some(Request::Update { incremental: true }));
        assert_eq!(
            next(),
            Some(Request::Key {
                scan_code: 0x1e,
                keysym: 0x61,
                down: true
            })
        );
        assert_eq!(
            next(),
            Some(Request::Pointer {
                position: (256, 2),
                buttons: 1
            })
        );
        assert_eq!(next(), None);
        assert!(script(&[6, 0, 0, 0, 255, 255, 255, 255]).request().is_err());
        assert!(script(&[99]).request().is_err());
    }

    #[test]
    fn only_changed_tiles_are_sent() {
        let before = Frame::blank(200, 130);
        let mut after = Frame::blank(200, 130);
        assert_eq!(changed_areas(Some(&before), &after), []);
        // One pixel in each of two neighbouring tiles, and one below them.
        for (x, y) in [(10, 10), (70, 10), (199, 129)] {
            after.pixels[(y * 200 + x) * 4] = 1;
        }
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            changed_areas(Some(&before), &after),
            [area(0, 0, 128, 64), area(192, 128, 8, 2)]
        );
        assert_eq!(changed_areas(None, &after), [area(0, 0, 200, 130)]);
        // A new size sends everything.
        assert_eq!(
            changed_areas(Some(&Frame::blank(10, 10)), &before),
            [area(0, 0, 200, 130)]
        );
    }

    #[test]
    fn a_first_frame_announces_size_and_keys_then_sends_pixels() {
        let mut pixels = Pixels::default();
        PixelChange::Encodings(vec![DESKTOP_SIZE, EXTENDED_KEYS]).apply(&mut pixels);
        PixelChange::Shifts([0, 8, 16]).apply(&mut pixels);
        let mut frame = Frame::blank(1, 1);
        frame.pixels = vec![1, 2, 3, 255];
        let mut output = Vec::new();
        let mut size = (5, 5);
        send_frame(&mut output, &pixels, &mut size, None, &frame).unwrap();
        assert_eq!(size, (1, 1));
        let mut expected = vec![0, 0, 0, 3];
        for encoding in [DESKTOP_SIZE, EXTENDED_KEYS, RAW] {
            expected.extend([0, 0, 0, 0, 0, 1, 0, 1]);
            expected.extend(encoding.to_be_bytes());
        }
        expected.extend([1, 2, 3, 0]);
        assert_eq!(output, expected);
    }

    #[test]
    fn jpeg_is_used_only_when_the_viewer_accepts_it() {
        let mut pixels = Pixels::default();
        PixelChange::Encodings(vec![TIGHT, -26]).apply(&mut pixels);
        assert_eq!(pixels.jpeg_quality, Some(76));
        PixelChange::Encodings(vec![-26]).apply(&mut pixels);
        assert_eq!(pixels.jpeg_quality, None);
    }

    #[test]
    fn lengths_use_as_few_bytes_as_possible() {
        assert_eq!(compact_length(127).unwrap(), [0x7f]);
        assert_eq!(compact_length(10_000).unwrap(), [0x90, 0x4e]);
        assert_eq!(compact_length((1 << 22) - 1).unwrap(), [0xff, 0xff, 0xff]);
        assert!(compact_length(1 << 22).is_err());
    }
}
