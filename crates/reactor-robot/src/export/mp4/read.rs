//! Reading the video tracks of an MP4 file: its boxes, walked, and each
//! `avc1` track's samples.

use std::ops::Range;

use super::{error, Mp4Error, Sample, VideoTrack};

/// A box: its type, and its payload's range in the file.
type Mp4Box = ([u8; 4], Range<usize>);

/// The boxes in `data[range]`.
fn boxes(data: &[u8], range: Range<usize>) -> Result<Vec<Mp4Box>, Mp4Error> {
    let mut out = Vec::new();
    let mut at = range.start;
    while at + 8 <= range.end {
        let size32 = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        let (header, size) = match size32 {
            0 => (8, range.end - at),
            1 => {
                let large = data
                    .get(at + 8..at + 16)
                    .ok_or_else(|| error("a box's 64-bit size is cut short"))?;
                let large = u64::from_be_bytes(large.try_into().unwrap());
                (
                    16,
                    usize::try_from(large).map_err(|_| error("a box is too large"))?,
                )
            }
            n => (8, n as usize),
        };
        let end = at.checked_add(size);
        if size < header || end.is_none_or(|end| end > range.end) {
            return Err(error(format!(
                "box {} runs past its parent",
                String::from_utf8_lossy(&kind)
            )));
        }
        out.push((kind, at + header..at + size));
        at += size;
    }
    Ok(out)
}

fn child(
    data: &[u8],
    range: Range<usize>,
    kind: &[u8; 4],
) -> Result<Option<Range<usize>>, Mp4Error> {
    Ok(boxes(data, range)?
        .into_iter()
        .find(|(k, _)| k == kind)
        .map(|(_, r)| r))
}

fn need(data: &[u8], range: Range<usize>, kind: &[u8; 4]) -> Result<Range<usize>, Mp4Error> {
    child(data, range, kind)?
        .ok_or_else(|| error(format!("no {} box", String::from_utf8_lossy(kind))))
}

/// Big-endian integers at offsets of a slice, failing past its end.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u16(&self, at: usize) -> Result<u16, Mp4Error> {
        self.0
            .get(at..at + 2)
            .map(|b| u16::from_be_bytes(b.try_into().unwrap()))
            .ok_or_else(|| error("a box is cut short"))
    }

    fn u32(&self, at: usize) -> Result<u32, Mp4Error> {
        self.0
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
            .ok_or_else(|| error("a box is cut short"))
    }

    fn u64(&self, at: usize) -> Result<u64, Mp4Error> {
        self.0
            .get(at..at + 8)
            .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
            .ok_or_else(|| error("a box is cut short"))
    }

    /// A full box's table: its entry count, then `width`-byte entries.
    fn table(&self, width: usize) -> Result<(usize, impl Fn(usize) -> usize), Mp4Error> {
        let count = self.u32(4)? as usize;
        if self.0.len() < 8 + count.saturating_mul(width) {
            return Err(error("a table runs past its box"));
        }
        Ok((count, move |i: usize| 8 + i * width))
    }
}

/// The video tracks of the MP4 file `data`, in the order the file holds
/// them.
///
/// # Errors
///
/// When the file is not an MP4 file this module can read, or a video track
/// is not H.264 in an `avc1` sample entry.
pub fn read_video_tracks(data: &[u8]) -> Result<Vec<VideoTrack>, Mp4Error> {
    let moov = need(data, 0..data.len(), b"moov")?;
    let mut tracks = Vec::new();
    for (kind, trak) in boxes(data, moov)? {
        if &kind != b"trak" {
            continue;
        }
        let mdia = need(data, trak, b"mdia")?;
        let hdlr = need(data, mdia.clone(), b"hdlr")?;
        if data.get(hdlr.start + 8..hdlr.start + 12) != Some(b"vide") {
            continue;
        }
        let minf = need(data, mdia, b"minf")?;
        let stbl = need(data, minf, b"stbl")?;
        tracks.push(read_track(data, stbl)?);
    }
    Ok(tracks)
}

fn read_track(data: &[u8], stbl: Range<usize>) -> Result<VideoTrack, Mp4Error> {
    let stsd = need(data, stbl.clone(), b"stsd")?;
    let entries = boxes(data, stsd.start + 8..stsd.end)?;
    let (kind, entry) = entries
        .first()
        .cloned()
        .ok_or_else(|| error("a video track has no sample entry"))?;
    if &kind != b"avc1" {
        return Err(error(format!(
            "a video track is {}, and only H.264 (avc1) is read",
            String::from_utf8_lossy(&kind)
        )));
    }
    // The visual sample entry's fixed fields are 78 bytes; its boxes follow.
    let fields = Reader(&data[entry.clone()]);
    let (width, height) = (fields.u16(24)?, fields.u16(26)?);
    if entry.len() < 78 {
        return Err(error("an avc1 sample entry is cut short"));
    }
    let avcc = need(data, entry.start + 78..entry.end, b"avcC")?;

    let stsz = Reader(&data[need(data, stbl.clone(), b"stsz")?]);
    let uniform = stsz.u32(4)? as usize;
    let count = stsz.u32(8)? as usize;
    let sizes = if uniform != 0 {
        vec![uniform; count]
    } else {
        if stsz.0.len() < 12 + count.saturating_mul(4) {
            return Err(error("stsz runs past its box"));
        }
        (0..count)
            .map(|i| stsz.u32(12 + i * 4).map(|n| n as usize))
            .collect::<Result<_, _>>()?
    };

    let offsets: Vec<u64> = if let Some(stco) = child(data, stbl.clone(), b"stco")? {
        let stco = Reader(&data[stco]);
        let (n, at) = stco.table(4)?;
        (0..n)
            .map(|i| stco.u32(at(i)).map(u64::from))
            .collect::<Result<_, _>>()?
    } else {
        let co64 = Reader(&data[need(data, stbl.clone(), b"co64")?]);
        let (n, at) = co64.table(8)?;
        (0..n).map(|i| co64.u64(at(i))).collect::<Result<_, _>>()?
    };

    let stsc = Reader(&data[need(data, stbl.clone(), b"stsc")?]);
    let (runs, at) = stsc.table(12)?;
    let runs: Vec<(u32, u32)> = (0..runs)
        .map(|i| Ok((stsc.u32(at(i))?, stsc.u32(at(i) + 4)?)))
        .collect::<Result<_, Mp4Error>>()?;

    let sync: Option<Vec<u32>> = match child(data, stbl, b"stss")? {
        Some(stss) => {
            let stss = Reader(&data[stss]);
            let (n, at) = stss.table(4)?;
            Some((0..n).map(|i| stss.u32(at(i))).collect::<Result<_, _>>()?)
        }
        None => None,
    };

    let mut samples = Vec::with_capacity(count);
    for (chunk, offset) in offsets.iter().enumerate() {
        let chunk = chunk as u32 + 1;
        let per_chunk = runs
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk)
            .map_or(0, |(_, n)| *n);
        let mut at = usize::try_from(*offset).map_err(|_| error("a chunk offset is too large"))?;
        for _ in 0..per_chunk {
            let index = samples.len();
            let Some(size) = sizes.get(index) else {
                break;
            };
            let bytes = data
                .get(at..at + size)
                .ok_or_else(|| error("a sample runs past the end of the file"))?;
            let number = index as u32 + 1;
            samples.push(Sample {
                data: bytes.to_vec(),
                sync: sync.as_ref().is_none_or(|s| s.contains(&number)),
            });
            at += size;
        }
    }
    if samples.len() != count {
        return Err(error(format!(
            "the chunks hold {} samples, and stsz lists {count}",
            samples.len()
        )));
    }
    Ok(VideoTrack {
        width,
        height,
        avcc: data[avcc].to_vec(),
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_whose_64_bit_size_overflows_is_an_error_not_a_panic() {
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"moov");
        data.extend_from_slice(&u64::MAX.to_be_bytes());
        data.extend_from_slice(&[0; 8]);
        assert!(boxes(&data, 0..data.len()).is_err());
    }

    #[test]
    fn what_is_not_an_mp4_file_is_refused() {
        assert!(read_video_tracks(b"not an mp4 file").is_err());
        assert!(read_video_tracks(&[0, 0, 0, 200, b'm', b'o', b'o', b'v']).is_err());
    }
}
