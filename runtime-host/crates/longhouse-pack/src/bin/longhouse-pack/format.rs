//! An address identifies a length-prefixed item in a compressed block. A recipe
//! alternates literal bytes and addresses. Only records may nest image recipes.
use super::{digest, Hash};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use longhouse_pack::{compress, compress_legacy, B64, LIMIT, RECORD};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap};

pub struct Item {
    pub kind: &'static str,
    pub path: Option<String>,
    pub hash: Hash,
    pub data: Vec<u8>,
}

impl Item {
    /// Keep opaque files verbatim unless this encoder can recreate every byte.
    pub fn prepare(self) -> Result<(Self, usize, i32)> {
        let size = self.data.len();
        ensure!(
            size <= LIMIT && digest(&self.data) == self.hash,
            "source hash or size mismatch"
        );

        if !matches!(self.kind, "raw" | "legacy" | "render")
            || !self.data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        {
            return Ok((self, size, 0));
        }
        let Ok(Some(n)) = zstd::zstd_safe::get_frame_content_size(&self.data) else {
            return Ok((self, size, 0));
        };
        if n >= LIMIT as u64 {
            return Ok((self, size, 0));
        }
        let decoded = zstd::bulk::decompress(&self.data, n as usize)?;
        let sign = if self.data[4] & 4 == 0 { -1 } else { 1 };
        let default = if self.kind == "render" { 7 } else { 5 };
        let levels = if decoded.len() >= 65536 && self.kind != "legacy" {
            [default, 3]
        } else {
            [3, default]
        };
        // The format records the signed level. Try both encoders in the
        // same order as the reader and only use a recipe on an exact match.
        type Encoder = fn(&[u8], i32) -> Result<Vec<u8>>;
        for (encoder, candidates) in [
            (compress as Encoder, levels),
            (compress_legacy, [3, default]),
        ] {
            for level in candidates {
                if encoder(&decoded, level * sign)? == self.data {
                    return Ok((
                        Self {
                            data: decoded,
                            ..self
                        },
                        size,
                        level * sign,
                    ));
                }
            }
        }
        Ok((self, size, 0))
    }
}

#[derive(Default)]
pub struct Builder {
    seq: u32,
    blocks: BTreeMap<&'static str, (u32, Vec<u8>)>,
    records: HashMap<Hash, u64>,
    blobs: HashMap<Hash, u64>,
    media: HashMap<Hash, u64>,
}

fn literal(dest: &mut Vec<u8>, data: &[u8]) {
    dest.extend((data.len() as u32).to_le_bytes());
    dest.extend(data);
}

fn alphabet(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

impl Builder {
    fn flush(&mut self, db: &Connection, lane: &str) -> Result<()> {
        let (id, buf) = self.blocks.remove(lane).context("missing block")?;
        let mut encoder = zstd::bulk::Compressor::new(6)?;
        encoder.include_checksum(true)?;
        db.prepare_cached("INSERT INTO blocks VALUES(?,?)")?
            .execute(params![id, encoder.compress(&buf)?])?;
        Ok(())
    }
    pub fn finish(mut self, db: &Connection) -> Result<()> {
        while let Some(&lane) = self.blocks.keys().next() {
            self.flush(db, lane)?;
        }
        Ok(())
    }
    fn save(&mut self, db: &Connection, lane: &'static str, data: &[u8]) -> Result<u64> {
        ensure!(data.len() + 4 <= LIMIT, "item exceeds block limit");
        if self
            .blocks
            .get(lane)
            .is_some_and(|(_, buf)| buf.len() + 4 + data.len() > LIMIT)
        {
            self.flush(db, lane)?;
        }
        let (id, buf) = self.blocks.entry(lane).or_insert_with(|| {
            self.seq += 1;
            (self.seq, Vec::new())
        });
        ensure!(*id < 1 << 29, "address space exhausted");
        let address = ((*id as u64) << 32) | buf.len() as u64;
        literal(buf, data);
        let threshold = if lane == "render" || lane == "rendered" {
            256 << 10
        } else {
            1 << 20
        };
        if buf.len() >= threshold {
            self.flush(db, lane)?;
        }
        Ok(address)
    }
    fn encoded(&mut self, db: &Connection, text: &[u8]) -> Result<u64> {
        let hash = digest(text);
        if let Some(&address) = self.blobs.get(&hash) {
            return Ok(address);
        }
        // STANDARD requires canonical padding and trailing bits.
        let media = STANDARD
            .decode(text)
            .ok()
            .and_then(|bytes| self.media.get(&digest(&bytes)).copied());
        let addr = match media {
            Some(address) => address | B64,
            None => self.save(db, "encoded", text)?,
        };
        self.blobs.insert(hash, addr);
        Ok(addr)
    }
    fn record(&mut self, db: &Connection, data: &[u8]) -> Result<u64> {
        let hash = digest(data);
        if let Some(&addr) = self.records.get(&hash) {
            return Ok(addr);
        }
        let mut parts = Vec::new();
        let (mut start, mut pos) = (0, 0);
        while pos + 4096 <= data.len() {
            if !alphabet(data[pos]) {
                pos += 1;
                continue;
            }
            let begin = pos;
            while pos < data.len() && alphabet(data[pos]) {
                pos += 1;
            }
            if pos - begin >= 4096 {
                for _ in 0..2 {
                    if data.get(pos) == Some(&b'=') {
                        pos += 1;
                    }
                }
                literal(&mut parts, &data[start..begin]);
                parts.extend(self.encoded(db, &data[begin..pos])?.to_le_bytes());
                start = pos;
            }
        }
        let addr = if start > 0 {
            literal(&mut parts, &data[start..]);
            self.save(db, "records", &parts)? | RECORD
        } else {
            self.save(db, "records", data)?
        };
        self.records.insert(hash, addr);
        Ok(addr)
    }
    fn recipe(&mut self, db: &Connection, kind: &str, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut start = 0;
        match kind {
            "raw" => {
                ensure!(
                    data.starts_with(b"LHRAW2\0\0") && data.len() >= 16,
                    "invalid raw header"
                );
                let mut pos = 16 + u32::from_be_bytes(data[12..16].try_into()?) as usize;
                ensure!(pos <= data.len(), "invalid raw metadata");
                while pos < data.len() {
                    let len = u32::from_be_bytes(
                        data.get(pos + 8..pos + 12)
                            .context("truncated record")?
                            .try_into()?,
                    ) as usize;
                    pos += 12;
                    literal(&mut out, &data[start..pos]);
                    let record = data
                        .get(pos..pos + len)
                        .context("invalid raw record length")?;
                    out.extend(self.record(db, record)?.to_le_bytes());
                    pos += len;
                    start = pos;
                }
            }
            "legacy" => {
                const KEY: &[u8] = b"\"raw_b64\":";
                let mut pos = 0;
                while let Some(i) = data[pos..].windows(KEY.len()).position(|v| v == KEY) {
                    pos += i + KEY.len();
                    while data.get(pos).is_some_and(u8::is_ascii_whitespace) {
                        pos += 1;
                    }
                    if data.get(pos) != Some(&b'"') {
                        continue;
                    }
                    pos += 1;
                    let Some(n) = data[pos..].iter().position(|&b| b == b'"') else {
                        break;
                    };
                    if let Ok(record) = STANDARD.decode(&data[pos..pos + n]) {
                        literal(&mut out, &data[start..pos]);
                        out.extend((self.record(db, &record)? | B64).to_le_bytes());
                        start = pos + n;
                    }
                    pos += n;
                }
            }
            "render" => {
                // Preserve byte order and whitespace rather than round-trip JSON.
                for (i, piece) in data.windows(3).enumerate() {
                    let end = i + 2;
                    if piece == b"},{" && end - start >= 96 {
                        let chunk = &data[start..end];
                        let hash = digest(chunk);
                        let addr = if let Some(&addr) = self.records.get(&hash) {
                            addr
                        } else {
                            let addr = self.save(db, "rendered", chunk)?;
                            self.records.insert(hash, addr);
                            addr
                        };
                        literal(&mut out, &[]);
                        out.extend(addr.to_le_bytes());
                        start = end;
                    }
                }
            }
            _ => unreachable!(),
        }
        literal(&mut out, &data[start..]);
        Ok(out)
    }

    pub fn add(&mut self, db: &Connection, (item, size, level): (Item, usize, i32)) -> Result<()> {
        let Item {
            kind,
            path,
            hash,
            data,
        } = item;
        let address = if level != 0 {
            let recipe = self.recipe(db, kind, &data)?;
            self.save(db, kind, &recipe)?
        } else if let Some(&addr) = self.media.get(&hash) {
            addr
        } else {
            let addr = self.save(db, "opaque", &data)?;
            if kind == "media" {
                self.media.insert(hash, addr);
            }
            addr
        };
        db.prepare_cached("INSERT INTO files VALUES(?,?,?,?,?,?)")?
            .execute(params![kind, hash, size, level, address, path])?;
        Ok(())
    }
}
