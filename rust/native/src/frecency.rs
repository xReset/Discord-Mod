//! Dependency-free codec for settings-proto/2 favorite GIFs.
use crate::model::FavoriteGif;
use std::collections::HashMap;

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64[(a >> 2) as usize] as char);
        out.push(BASE64[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64[(c & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    let data = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
    let padding = bytes.len() - data;
    if data % 4 == 1
        || padding > 2
        || bytes[data..].iter().any(|&b| b != b'=')
        || (padding > 0 && (bytes.len() % 4 != 0 || padding != (4 - data % 4) % 4))
    {
        return Err("Invalid base64 length or padding".into());
    }
    let mut out = Vec::new();
    let mut bits = 0u32;
    let mut count = 0;
    for &byte in &bytes[..data] {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("Invalid base64 character".into()),
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    if bits != 0 {
        return Err("Invalid base64 trailing bits".into());
    }
    Ok(out)
}

fn varint(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value = 0;
    for shift in (0..70).step_by(7) {
        let byte = *bytes.get(*pos).ok_or("Truncated protobuf varint")?;
        *pos += 1;
        if shift == 63 && byte > 1 {
            return Err("Overflowing protobuf varint".into());
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(value);
        }
    }
    Err("Overflowing protobuf varint".into())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

struct Field<'a> {
    number: u32,
    wire: u8,
    data: &'a [u8],
    raw: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or("Protobuf length overflow")?;
        let data = self
            .bytes
            .get(self.pos..end)
            .ok_or("Truncated protobuf field")?;
        self.pos = end;
        Ok(data)
    }

    fn key(&mut self) -> Result<(u32, u8), String> {
        let key = varint(self.bytes, &mut self.pos)?;
        if key >> 3 == 0 || key >> 3 > 0x1fff_ffff {
            return Err("Invalid protobuf field number".into());
        }
        Ok(((key >> 3) as u32, (key & 7) as u8))
    }

    fn value(&mut self, number: u32, wire: u8, depth: usize) -> Result<&'a [u8], String> {
        let start = self.pos;
        match wire {
            0 => {
                varint(self.bytes, &mut self.pos)?;
            }
            1 => {
                self.take(8)?;
            }
            2 => {
                let len = usize::try_from(varint(self.bytes, &mut self.pos)?)
                    .map_err(|_| "Protobuf length overflow")?;
                return self.take(len);
            }
            3 => {
                if depth >= 64 {
                    return Err("Protobuf groups nested too deeply".into());
                }
                loop {
                    let (inner, wire) = self.key()?;
                    if wire == 4 {
                        if inner != number {
                            return Err("Mismatched protobuf end group".into());
                        }
                        break;
                    }
                    self.value(inner, wire, depth + 1)?;
                }
            }
            5 => {
                self.take(4)?;
            }
            _ => return Err("Invalid protobuf wire type".into()),
        }
        Ok(&self.bytes[start..self.pos])
    }

    fn next(&mut self) -> Result<Option<Field<'a>>, String> {
        if self.pos == self.bytes.len() {
            return Ok(None);
        }
        let start = self.pos;
        let (number, wire) = self.key()?;
        let data = self.value(number, wire, 0)?;
        Ok(Some(Field {
            number,
            wire,
            data,
            raw: &self.bytes[start..self.pos],
        }))
    }
}

fn string(bytes: &[u8]) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| "Invalid protobuf UTF-8".into())
}

fn empty_gif() -> FavoriteGif {
    FavoriteGif {
        url: String::new(),
        src: String::new(),
        format: 0,
        width: 0,
        height: 0,
        order: 0,
    }
}

fn read_gif(bytes: &[u8], gif: &mut FavoriteGif) -> Result<(), String> {
    let mut reader = Reader::new(bytes);
    while let Some(field) = reader.next()? {
        match (field.number, field.wire) {
            (2, 2) => gif.src = string(field.data)?,
            (1 | 3 | 4 | 5, 0) => {
                // Protobuf uint32 keeps the low 32 bits of a wire varint.
                let value = varint(field.data, &mut 0)? as u32;
                match field.number {
                    1 => gif.format = value,
                    3 => gif.width = value,
                    4 => gif.height = value,
                    5 => gif.order = value,
                    _ => unreachable!(),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_favorites(bytes: &[u8], gifs: &mut HashMap<String, FavoriteGif>) -> Result<(), String> {
    let mut reader = Reader::new(bytes);
    while let Some(field) = reader.next()? {
        if (field.number, field.wire) != (1, 2) {
            continue;
        }
        let mut entry = Reader::new(field.data);
        let mut gif = empty_gif();
        while let Some(field) = entry.next()? {
            match (field.number, field.wire) {
                (1, 2) => gif.url = string(field.data)?,
                (2, 2) => read_gif(field.data, &mut gif)?,
                _ => {}
            }
        }
        // Protobuf map semantics: the last entry for a key wins.
        gifs.insert(gif.url.clone(), gif);
    }
    Ok(())
}

/// Returns favorites ordered newest first and the original decoded protobuf as
/// the preservation seed for `encode_favorite_gifs`.
pub fn decode_favorite_gifs(encoded: &str) -> Result<(Vec<FavoriteGif>, Vec<u8>), String> {
    let bytes = base64_decode(encoded)?;
    let mut reader = Reader::new(&bytes);
    let mut gifs = HashMap::new();
    while let Some(field) = reader.next()? {
        if (field.number, field.wire) == (2, 2) {
            read_favorites(field.data, &mut gifs)?;
        }
    }
    let mut gifs: Vec<_> = gifs.into_values().collect();
    gifs.sort_by(|a, b| b.order.cmp(&a.order).then_with(|| a.url.cmp(&b.url)));
    Ok((gifs, bytes))
}

fn put_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 128 {
        out.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_bytes(number: u32, bytes: &[u8], out: &mut Vec<u8>) {
    put_varint((u64::from(number) << 3) | 2, out);
    put_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn put_u32(number: u32, value: u32, out: &mut Vec<u8>) {
    if value != 0 {
        put_varint(u64::from(number) << 3, out);
        put_varint(u64::from(value), out);
    }
}

/// Replaces FavoriteGIFs while retaining other top-level fields byte for byte.
/// Pass the bytes returned by decode as `original`; invalid seeds are ignored.
/// Unknown fields inside FavoriteGIFs are replaced along with the favorites.
pub fn encode_favorite_gifs(gifs: &[FavoriteGif], original: Option<&[u8]>) -> String {
    let mut out = Vec::new();
    if let Some(original) = original {
        let mut reader = Reader::new(original);
        loop {
            match reader.next() {
                Ok(Some(field)) => {
                    if (field.number, field.wire) != (2, 2) {
                        out.extend_from_slice(field.raw);
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    out.clear();
                    break;
                }
            }
        }
    }
    let mut favorites = Vec::new();
    for gif in gifs {
        let mut value = Vec::new();
        put_u32(1, gif.format, &mut value);
        if !gif.src.is_empty() {
            put_bytes(2, gif.src.as_bytes(), &mut value);
        }
        put_u32(3, gif.width, &mut value);
        put_u32(4, gif.height, &mut value);
        put_u32(5, gif.order, &mut value);
        let mut entry = Vec::new();
        put_bytes(1, gif.url.as_bytes(), &mut entry);
        put_bytes(2, &value, &mut entry);
        put_bytes(1, &entry, &mut favorites);
    }
    put_bytes(2, &favorites, &mut out);
    base64_encode(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif(url: &str, order: u32) -> FavoriteGif {
        FavoriteGif {
            url: url.into(),
            src: "https://cdn/雪.gif".into(),
            format: 2,
            width: 640,
            height: 480,
            order,
        }
    }

    #[test]
    fn base64_vectors_and_invalid_input() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(plain.as_bytes()), encoded);
            assert_eq!(base64_decode(encoded).unwrap(), plain.as_bytes());
            assert_eq!(
                base64_decode(encoded.trim_end_matches('=')).unwrap(),
                plain.as_bytes()
            );
        }
        let all: Vec<_> = (0..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&all)).unwrap(), all);
        for bad in [
            "a", "=", "====", "Zg=", "Zg===", "Z=g=", "Zh==", "Zm9=", "!!!!", "Z g==", "雪",
        ] {
            assert!(base64_decode(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn known_wire_fixture_and_defaults() {
        // field 2 -> field 1 map entry -> key "u", value {format:2, src:"s", width:3, height:4, order:5}.
        let bytes = [
            0x12, 18, 0x0a, 16, 0x0a, 1, b'u', 0x12, 11, 8, 2, 0x12, 1, b's', 0x18, 3, 0x20, 4,
            0x28, 5,
        ];
        let expected = FavoriteGif {
            url: "u".into(),
            src: "s".into(),
            format: 2,
            width: 3,
            height: 4,
            order: 5,
        };
        assert_eq!(
            decode_favorite_gifs(&base64_encode(&bytes)).unwrap().0,
            vec![expected.clone()]
        );
        assert_eq!(
            base64_decode(&encode_favorite_gifs(&[expected], None)).unwrap(),
            bytes
        );
        assert_eq!(
            decode_favorite_gifs("EgIKAA==").unwrap().0,
            vec![empty_gif()]
        );
        assert!(decode_favorite_gifs("").unwrap().0.is_empty());
        assert!(decode_favorite_gifs(&encode_favorite_gifs(&[], None))
            .unwrap()
            .0
            .is_empty());
    }

    #[test]
    fn roundtrip_sort_duplicates_and_u32_limits() {
        let gifs = vec![gif("a", 1), gif("b", u32::MAX), gif("a", 3)];
        let (decoded, _) = decode_favorite_gifs(&encode_favorite_gifs(&gifs, None)).unwrap();
        assert_eq!(decoded, vec![gifs[1].clone(), gifs[2].clone()]);
        let mut maximum = gif("max", u32::MAX);
        maximum.width = u32::MAX;
        maximum.height = u32::MAX;
        maximum.format = u32::MAX;
        assert_eq!(
            decode_favorite_gifs(&encode_favorite_gifs(&[maximum.clone()], None))
                .unwrap()
                .0,
            vec![maximum]
        );
    }

    #[test]
    fn preserves_unknown_wire_types_and_replaces_old_favorites() {
        let unknown = vec![
            8, 150, 1, 0x19, 1, 2, 3, 4, 5, 6, 7, 8, 0x22, 3, 0xff, 0, 1, 0x2d, 1, 2, 3, 4, 0x33,
            8, 1, 0x34,
        ];
        let old = base64_decode(&encode_favorite_gifs(&[gif("old", 1)], None)).unwrap();
        let mut original = unknown.clone();
        original.extend(&old);
        original.extend(&old);
        let (_, seed) = decode_favorite_gifs(&base64_encode(&original)).unwrap();
        assert_eq!(seed, original);
        let replacement = vec![gif("new", 2)];
        let (decoded, raw) =
            decode_favorite_gifs(&encode_favorite_gifs(&replacement, Some(&seed))).unwrap();
        assert_eq!(decoded, replacement);
        assert!(raw.starts_with(&unknown));
        let mut reader = Reader::new(&raw[unknown.len()..]);
        assert_eq!(reader.next().unwrap().unwrap().number, 2);
        assert!(reader.next().unwrap().is_none());
        let (empty, raw) = decode_favorite_gifs(&encode_favorite_gifs(&[], Some(&seed))).unwrap();
        assert!(empty.is_empty());
        assert!(raw.starts_with(&unknown));
    }

    #[test]
    fn malformed_protobuf_is_rejected() {
        let mut invalid = vec![
            vec![0],
            vec![8, 128],
            vec![0x12, 5],
            vec![0x19, 1],
            vec![0x2d, 1],
            vec![0x0e],
            vec![0x0c],
            vec![0x0b],
            vec![0x0b, 0x14],
            vec![0x12, 2, 0x0a, 1],
            vec![0x12, 5, 0x0a, 3, 0x0a, 1, 0xff],
            vec![0x12, 7, 0x0a, 5, 0x12, 3, 0x12, 1, 0xff],
        ];
        let mut overflow = vec![8];
        overflow.extend([0xff; 10]);
        invalid.push(overflow);
        let mut deep = vec![0x0b; 65];
        deep.extend([0x0c; 65]);
        invalid.push(deep);
        for bytes in invalid {
            assert!(
                decode_favorite_gifs(&base64_encode(&bytes)).is_err(),
                "{bytes:?}"
            );
        }
    }
}
