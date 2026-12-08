//! **Beta.** Windows cursor packs — `.cur` / `.ani` files and the
//! `install.inf` that names which file is which cursor. Decodes into the same
//! [`Image`] frames as [`crate::xcursor`], so a pack can be installed directly
//! or converted to an XCursor theme with [`crate::xcursor::write`].
//!
//! - `.cur` is the `.ico` container with a hotspot per entry; each entry is a
//!   PNG or a bottom-up DIB (32-bit with alpha, or 1/4/8/24-bit + AND mask).
//! - `.ani` is RIFF `ACON`: an `anih` header, optional `rate` / `seq `
//!   chunks, and a `LIST fram` of `.cur` frames. Frames keep their delay, so
//!   the XCursor output animates on Linux; [`crate::install`] shows frame one.

use crate::{Cursor, Image};

const MAX_DIM: u32 = 1024;

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// Decode a `.cur` or `.ani` file into frames, sorted by size (animation
/// frames of one size consecutive) — the order [`crate::xcursor::write`]
/// wants. `None` on anything malformed.
pub fn parse(data: &[u8]) -> Option<Vec<Image>> {
    let mut images = if data.get(..4)? == b"RIFF" {
        parse_ani(data)?
    } else {
        parse_cur(data, 0)?
    };
    // Stable: frames of one size stay in animation order.
    images.sort_by_key(|i| i.size);
    (!images.is_empty()).then_some(images)
}

/// Every entry of a `.cur` (or `.ico`, hotspot 0,0) file.
fn parse_cur(data: &[u8], delay: u32) -> Option<Vec<Image>> {
    let kind = u16_at(data, 2)?;
    if u16_at(data, 0)? != 0 || !(kind == 1 || kind == 2) {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..u16_at(data, 4)? as usize {
        let e = 6 + i * 16;
        let hotspot = if kind == 2 {
            (u16_at(data, e + 4)? as u32, u16_at(data, e + 6)? as u32)
        } else {
            (0, 0)
        };
        let (len, off) = (
            u32_at(data, e + 8)? as usize,
            u32_at(data, e + 12)? as usize,
        );
        let bytes = data.get(off..off.checked_add(len)?)?;
        let (width, height, bgra) = if bytes.starts_with(b"\x89PNG") {
            decode_png(bytes)?
        } else {
            decode_dib(bytes)?
        };
        out.push(Image {
            size: width.max(height),
            width,
            height,
            hotspot,
            delay,
            bgra,
        });
    }
    Some(out)
}

fn premultiply(b: u8, g: u8, r: u8, a: u8) -> [u8; 4] {
    let m = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    [m(b), m(g), m(r), a]
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return None;
    }
    let bgra = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()]
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| premultiply(p[2], p[1], p[0], p[3]))
            .collect(),
        png::ColorType::GrayscaleAlpha => buf[..info.buffer_size()]
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| premultiply(p[0], p[0], p[0], p[1]))
            .collect(),
        _ => return None,
    };
    Some((w, h, bgra))
}

/// A BITMAPINFOHEADER DIB, height doubled for the AND mask, rows bottom-up.
fn decode_dib(d: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let hdr = u32_at(d, 0)? as usize;
    let w = u32_at(d, 4)?;
    let h = u32_at(d, 8)? / 2;
    let bpp = u16_at(d, 14)? as u32;
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM || u32_at(d, 16)? != 0 {
        return None;
    }
    let colors = match u32_at(d, 32)? {
        0 if bpp <= 8 => 1 << bpp,
        n => n,
    } as usize;
    let palette = hdr;
    let xor = palette + if bpp <= 8 { colors * 4 } else { 0 };
    let xor_stride = (w * bpp).div_ceil(32) as usize * 4;
    let and = xor + xor_stride * h as usize;
    let and_stride = w.div_ceil(32) as usize * 4;
    d.get(..and + and_stride * h as usize)?;
    // A 32-bit DIB with all-zero alpha predates alpha cursors: like the lower
    // depths, its transparency is in the AND mask.
    let use_alpha = bpp == 32
        && (0..h as usize).any(|y| {
            let row = &d[xor + y * xor_stride..][..w as usize * 4];
            row.as_chunks::<4>().0.iter().any(|p| p[3] != 0)
        });
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for y in (0..h as usize).rev() {
        let src = xor + y * xor_stride;
        let mask = and + y * and_stride;
        for x in 0..w as usize {
            let [b, g, r, a] = match bpp {
                32 => d[src + x * 4..][..4].try_into().ok()?,
                24 => [d[src + x * 3], d[src + x * 3 + 1], d[src + x * 3 + 2], 255],
                1 | 4 | 8 => {
                    let bit = x * bpp as usize;
                    let idx = (d[src + bit / 8] >> (8 - bpp as usize - bit % 8)) as usize
                        & ((1 << bpp) - 1);
                    let p = d.get(palette + idx * 4..palette + idx * 4 + 3)?;
                    [p[0], p[1], p[2], 255]
                }
                _ => return None,
            };
            let a = if use_alpha {
                a
            } else if d[mask + x / 8] & (0x80 >> (x % 8)) != 0 {
                0
            } else {
                255
            };
            bgra.extend_from_slice(&premultiply(b, g, r, a));
        }
    }
    Some((w, h, bgra))
}

/// RIFF chunks in `d[start..end]`: (id, body).
fn chunks(d: &[u8], mut at: usize, end: usize) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    while at + 8 <= end {
        let Some(len) = u32_at(d, at + 4).map(|l| l as usize) else {
            break;
        };
        let Some(body) = d.get(at + 8..(at + 8).saturating_add(len).min(end)) else {
            break;
        };
        out.push((&d[at..at + 4], body));
        at += 8 + len + (len & 1);
    }
    out
}

fn parse_ani(d: &[u8]) -> Option<Vec<Image>> {
    if d.get(8..12)? != b"ACON" {
        return None;
    }
    let end = (u32_at(d, 4)? as usize + 8).min(d.len());
    let (mut default_rate, mut rates, mut seq, mut frames) =
        (10, Vec::new(), Vec::new(), Vec::new());
    for (id, body) in chunks(d, 12, end) {
        match id {
            b"anih" => default_rate = u32_at(body, 28)?.max(1),
            b"rate" => {
                rates = body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c))
                    .collect()
            }
            b"seq " => {
                seq = body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c) as usize)
                    .collect()
            }
            b"LIST" if body.get(..4) == Some(b"fram") => {
                let base = body.as_ptr() as usize - d.as_ptr() as usize;
                frames = chunks(d, base + 4, base + body.len())
                    .into_iter()
                    .filter(|(id, _)| *id == b"icon")
                    .map(|(_, b)| b)
                    .collect();
            }
            _ => {}
        }
    }
    if seq.is_empty() {
        seq = (0..frames.len()).collect();
    }
    let mut out = Vec::new();
    for (step, &frame) in seq.iter().enumerate() {
        // Rates are in jiffies (1/60 s).
        let jiffies = rates.get(step).copied().unwrap_or(default_rate);
        out.extend(parse_cur(frames.get(frame)?, jiffies * 1000 / 60)?);
    }
    Some(out)
}

/// The cursors each Windows scheme role stands for, in the order a scheme
/// lists them (Arrow, Help, AppStarting, Wait, Crosshair, IBeam, NWPen, No,
/// SizeNS, SizeWE, SizeNWSE, SizeNESW, SizeAll, UpArrow, Hand, Pin, Person,
/// then clickgen's Pan and Grabbing). Roles with no counterpart here are
/// empty. SizeAll stands in for the hands until Pan / Grabbing replace them.
const ROLES: &[&[Cursor]] = &[
    &[Cursor::Arrow, Cursor::ContextualMenu],
    &[],
    &[],
    &[],
    &[Cursor::Crosshair],
    &[Cursor::IBeam, Cursor::IBeamVertical],
    &[],
    &[Cursor::OperationNotAllowed],
    &[Cursor::ResizeUpDown, Cursor::ResizeUp, Cursor::ResizeDown],
    &[
        Cursor::ResizeLeftRight,
        Cursor::ResizeLeft,
        Cursor::ResizeRight,
    ],
    &[Cursor::ResizeUpLeftDownRight],
    &[Cursor::ResizeUpRightDownLeft],
    &[Cursor::ClosedHand, Cursor::OpenHand],
    &[],
    &[Cursor::PointingHand, Cursor::DragLink, Cursor::DragCopy],
    &[],
    &[],
    &[Cursor::OpenHand],
    &[Cursor::ClosedHand],
];

/// From an `install.inf`'s text, which file each cursor uses: the scheme
/// line (`HKCU,"Control Panel\Cursors\Schemes",…,"%10%\…\%pointer%,…"`) lists
/// the role files in order, with `%name%` resolved through `[Strings]`.
/// Takes the file's bytes (`.inf` files are often UTF-16) and returns bare
/// file names (no directories), in scheme order: when a cursor appears twice,
/// the later entry is the closer match. Empty if there is no scheme.
pub fn scheme(inf: &[u8]) -> Vec<(Cursor, String)> {
    let inf = match inf {
        [0xff, 0xfe, rest @ ..] => String::from_utf16_lossy(
            &rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect::<Vec<_>>(),
        ),
        _ => String::from_utf8_lossy(inf).into_owned(),
    };
    let mut strings = std::collections::HashMap::new();
    let mut in_strings = false;
    let mut list = None;
    for line in inf.lines().map(str::trim) {
        if line.starts_with('[') {
            in_strings = line.eq_ignore_ascii_case("[Strings]");
        } else if in_strings && let Some((k, v)) = line.split_once('=') {
            strings.insert(
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
        } else if line.to_ascii_lowercase().contains("cursors\\schemes") {
            list = line.rsplit('"').nth(1).map(str::to_string);
        }
    }
    let Some(list) = list else {
        return Vec::new();
    };
    let expand = |s: &str| {
        s.split('%')
            .enumerate()
            .map(|(i, part)| match i % 2 {
                1 => strings
                    .get(&part.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_default(),
                _ => part.to_string(),
            })
            .collect::<String>()
    };
    let mut out = Vec::new();
    for (role, item) in list.split(',').enumerate() {
        let path = expand(item.trim());
        let file = path.rsplit(['\\', '/']).next().unwrap_or("").trim();
        if file.is_empty() {
            continue;
        }
        for cursor in ROLES.get(role).copied().unwrap_or_default() {
            out.push((*cursor, file.to_string()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2×2 32-bit `.cur`: one opaque red pixel, three transparent.
    fn tiny_cur(hot: (u16, u16)) -> Vec<u8> {
        let mut dib = Vec::new();
        for v in [40u32, 2, 4] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        // Bottom-up: bottom row transparent, top row red + transparent.
        dib.extend_from_slice(&[0; 8]);
        dib.extend_from_slice(&[0, 0, 255, 255, 0, 0, 0, 0]);
        dib.extend_from_slice(&[0; 8]); // AND mask, 2 rows × 4 bytes
        let mut cur = Vec::new();
        for v in [0u16, 2, 1] {
            cur.extend_from_slice(&v.to_le_bytes());
        }
        cur.extend_from_slice(&[2, 2, 0, 0]);
        cur.extend_from_slice(&hot.0.to_le_bytes());
        cur.extend_from_slice(&hot.1.to_le_bytes());
        cur.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        cur.extend_from_slice(&22u32.to_le_bytes());
        cur.extend_from_slice(&dib);
        cur
    }

    #[test]
    fn cur_decodes_pixels_and_hotspot() {
        let img = &parse(&tiny_cur((1, 0))).unwrap()[0];
        assert_eq!((img.width, img.height, img.hotspot), (2, 2, (1, 0)));
        assert_eq!(&img.bgra[..4], &[0, 0, 255, 255]);
        assert_eq!(&img.bgra[4..], &[0; 12]);
    }

    #[test]
    fn ani_keeps_frames_and_rates() {
        let chunk = |id: &[u8], body: &[u8]| {
            let mut c = id.to_vec();
            c.extend_from_slice(&(body.len() as u32).to_le_bytes());
            c.extend_from_slice(body);
            if body.len() % 2 == 1 {
                c.push(0);
            }
            c
        };
        let mut anih = vec![0u8; 36];
        anih[28..32].copy_from_slice(&6u32.to_le_bytes());
        let mut fram = b"fram".to_vec();
        fram.extend(chunk(b"icon", &tiny_cur((0, 0))));
        fram.extend(chunk(b"icon", &tiny_cur((1, 1))));
        let mut rate = Vec::new();
        for r in [3u32, 12] {
            rate.extend_from_slice(&r.to_le_bytes());
        }
        let mut body = b"ACON".to_vec();
        body.extend(chunk(b"anih", &anih));
        body.extend(chunk(b"rate", &rate));
        body.extend(chunk(b"LIST", &fram));
        let ani = chunk(b"RIFF", &body);
        let frames = parse(&ani).unwrap();
        let got: Vec<_> = frames.iter().map(|f| (f.hotspot, f.delay)).collect();
        assert_eq!(got, [((0, 0), 50), ((1, 1), 200)]);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse(b"nope"), None);
        let mut cur = tiny_cur((0, 0));
        cur.truncate(cur.len() - 1);
        assert_eq!(parse(&cur), None);
    }

    #[test]
    fn scheme_resolves_strings() {
        let inf = r#"
[DefaultInstall]
AddReg = Scheme.Reg

[Scheme.Reg]
HKCU,"Control Panel\Cursors\Schemes","%SCHEME_NAME%",,"%10%\%CUR_DIR%\%pointer%,%10%\%CUR_DIR%\%help%,,,,%10%\%CUR_DIR%\%Text%"

[Strings]
CUR_DIR = "Cursors\Neat"
SCHEME_NAME = "Neat"
pointer = "Normal.cur"
help = "Help.cur"
text = "Beam.ani"
"#;
        let map = scheme(inf.as_bytes());
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(inf.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(scheme(&utf16), map);
        assert!(map.contains(&(Cursor::Arrow, "Normal.cur".into())));
        assert!(map.contains(&(Cursor::IBeam, "Beam.ani".into())));
        assert!(!map.iter().any(|(_, f)| f == "Help.cur"));
    }
}
