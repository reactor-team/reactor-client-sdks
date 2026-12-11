//! Just enough MP4 to move H.264 samples from one file to another, without
//! decoding them: read the video tracks of a step's `inputs.mp4`, and write
//! one track of samples, one after another at a constant rate.
//!
//! Only H.264 in `avc1` sample entries is read; a step saved in another
//! codec is refused, as the runtime saves H.264 unless its model asks for
//! H.265.

use std::ops::Range;

/// Why an MP4 file could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Mp4Error(pub String);

fn error(message: impl Into<String>) -> Mp4Error {
    Mp4Error(message.into())
}

/// One sample of a video track: an access unit, its NAL units each behind
/// a big-endian length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// The sample's bytes, as the file holds them.
    pub data: Vec<u8>,
    /// Whether it decodes on its own: an IDR picture.
    pub sync: bool,
}

/// A video track of an MP4 file, with its samples in decode order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrack {
    /// The picture's width, in pixels.
    pub width: u16,
    /// The picture's height, in pixels.
    pub height: u16,
    /// The `avcC` box's payload: the SPS and PPS the samples decode with,
    /// and the size of each NAL unit's length.
    pub avcc: Vec<u8>,
    /// The samples, in decode order.
    pub samples: Vec<Sample>,
}

impl VideoTrack {
    /// The bytes before each NAL unit that give its length: 1, 2 or 4.
    pub fn length_size(&self) -> usize {
        self.avcc.get(4).map_or(4, |b| usize::from(b & 0b11) + 1)
    }

    /// The SPS and then the PPS NAL units of the track.
    pub fn parameter_sets(&self) -> Vec<&[u8]> {
        let avcc = &self.avcc;
        let mut sets = Vec::new();
        let mut at = 5;
        for count_mask in [0x1f_u8, 0xff] {
            let Some(&count) = avcc.get(at) else {
                return sets;
            };
            at += 1;
            for _ in 0..(count & count_mask) {
                let Some(len) = avcc.get(at..at + 2) else {
                    return sets;
                };
                let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                let Some(set) = avcc.get(at + 2..at + 2 + len) else {
                    return sets;
                };
                sets.push(set);
                at += 2 + len;
            }
        }
        sets
    }

    /// `sample` as an Annex B stream that decodes on its own: the parameter
    /// sets, then its NAL units, each behind a start code.
    ///
    /// # Errors
    ///
    /// When a NAL unit's length runs past the end of the sample.
    pub fn annex_b(&self, sample: &Sample) -> Result<Vec<u8>, Mp4Error> {
        const START: [u8; 4] = [0, 0, 0, 1];
        let mut out = Vec::with_capacity(sample.data.len() + 64);
        for set in self.parameter_sets() {
            out.extend_from_slice(&START);
            out.extend_from_slice(set);
        }
        let size = self.length_size();
        let data = &sample.data;
        let mut at = 0;
        while at < data.len() {
            let len = data
                .get(at..at + size)
                .ok_or_else(|| error("a NAL unit's length is cut short"))?
                .iter()
                .fold(0_usize, |n, b| (n << 8) | usize::from(*b));
            let nal = data
                .get(at + size..at + size + len)
                .ok_or_else(|| error("a NAL unit runs past its sample"))?;
            out.extend_from_slice(&START);
            out.extend_from_slice(nal);
            at += size + len;
        }
        Ok(out)
    }
}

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

fn bx(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(
        &u32::try_from(size)
            .expect("a header box fits")
            .to_be_bytes(),
    );
    out.extend_from_slice(kind);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, parts: &[&[u8]]) -> Vec<u8> {
    let mut header = flags.to_be_bytes();
    header[0] = version;
    let mut all = vec![&header[..]];
    all.extend_from_slice(parts);
    bx(kind, &all)
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn matrix() -> Vec<u8> {
    MATRIX.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// Ticks per frame in the files written: the timescale is `fps` times this.
const TICKS_PER_FRAME: u32 = 1_000;

/// The highest rate a written file can hold: its timescale, `fps` times
/// [`TICKS_PER_FRAME`], is a 32-bit field.
pub const MAX_FPS: u32 = u32::MAX / TICKS_PER_FRAME;

/// The timescale of a file written at `fps` frames a second, 0 taken as 1.
///
/// # Errors
///
/// When `fps` is above [`MAX_FPS`], whose timescale does not fit in the
/// file.
pub fn timescale(fps: u32) -> Result<u32, Mp4Error> {
    fps.max(1).checked_mul(TICKS_PER_FRAME).ok_or_else(|| {
        error(format!(
            "{fps} frames a second is too high for an MP4 timescale (at most {MAX_FPS})"
        ))
    })
}

/// An MP4 file of one H.264 track: `samples`, each a sync sample in the
/// length-prefixed form of `avcc`, one after another at `fps` frames a
/// second, `width` by `height`. The movie comes before the media, so the
/// file plays while it downloads.
///
/// # Errors
///
/// As [`timescale`], when `fps` is above [`MAX_FPS`].
pub fn write_video(
    width: u16,
    height: u16,
    avcc: &[u8],
    samples: &[&[u8]],
    fps: u32,
) -> Result<Vec<u8>, Mp4Error> {
    let timescale = timescale(fps)?;
    let count = u32::try_from(samples.len()).expect("fewer than 2^32 samples");
    let duration = u64::from(count) * u64::from(TICKS_PER_FRAME);
    let media: usize = samples.iter().map(|s| s.len()).sum();
    let ftyp = bx(
        b"ftyp",
        &[b"isom", &0x200_u32.to_be_bytes(), b"isomiso2avc1mp41"],
    );
    let large = (media as u64) + 1_000_000 > u64::from(u32::MAX);
    let moov_with = |first: u64| {
        let mut offsets = Vec::with_capacity(samples.len() * 8);
        let mut at = first;
        for sample in samples {
            if large {
                offsets.extend_from_slice(&at.to_be_bytes());
            } else {
                offsets.extend_from_slice(&(at as u32).to_be_bytes());
            }
            at += sample.len() as u64;
        }
        moov(
            width, height, avcc, samples, timescale, duration, large, &offsets,
        )
    };
    let mdat_header = if large { 16 } else { 8 };
    let moov_len = moov_with(0).len();
    let first = (ftyp.len() + moov_len + mdat_header) as u64;
    let moov = moov_with(first);
    let mut out = Vec::with_capacity(first as usize + media);
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    if large {
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(media as u64 + 16).to_be_bytes());
    } else {
        out.extend_from_slice(&((media + 8) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
    }
    for sample in samples {
        out.extend_from_slice(sample);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn moov(
    width: u16,
    height: u16,
    avcc: &[u8],
    samples: &[&[u8]],
    timescale: u32,
    duration: u64,
    large: bool,
    offsets: &[u8],
) -> Vec<u8> {
    let count = samples.len() as u32;
    let duration32 = u32::try_from(duration).unwrap_or(u32::MAX);
    let zero4 = [0_u8; 4];
    let mvhd = full(
        b"mvhd",
        0,
        0,
        &[
            &zero4,
            &zero4,
            &timescale.to_be_bytes(),
            &duration32.to_be_bytes(),
            &0x0001_0000_u32.to_be_bytes(),
            &0x0100_u16.to_be_bytes(),
            &[0; 10],
            &matrix(),
            &[0; 24],
            &2_u32.to_be_bytes(),
        ],
    );
    let tkhd = full(
        b"tkhd",
        0,
        3,
        &[
            &zero4,
            &zero4,
            &1_u32.to_be_bytes(),
            &zero4,
            &duration32.to_be_bytes(),
            &[0; 8],
            &[0; 8],
            &matrix(),
            &(u32::from(width) << 16).to_be_bytes(),
            &(u32::from(height) << 16).to_be_bytes(),
        ],
    );
    let mdhd = full(
        b"mdhd",
        0,
        0,
        &[
            &zero4,
            &zero4,
            &timescale.to_be_bytes(),
            &duration32.to_be_bytes(),
            // "und", packed five bits a letter.
            &0x55c4_u16.to_be_bytes(),
            &[0; 2],
        ],
    );
    let hdlr = full(
        b"hdlr",
        0,
        0,
        &[&zero4, b"vide", &[0; 12], b"VideoHandler\0"],
    );
    let vmhd = full(b"vmhd", 0, 1, &[&[0; 8]]);
    let dinf = bx(
        b"dinf",
        &[&full(
            b"dref",
            0,
            0,
            &[&1_u32.to_be_bytes(), &full(b"url ", 0, 1, &[])],
        )],
    );
    let avc1 = bx(
        b"avc1",
        &[
            &[0; 6],
            &1_u16.to_be_bytes(),
            &[0; 16],
            &width.to_be_bytes(),
            &height.to_be_bytes(),
            &0x0048_0000_u32.to_be_bytes(),
            &0x0048_0000_u32.to_be_bytes(),
            &zero4,
            &1_u16.to_be_bytes(),
            &[0; 32],
            &0x0018_u16.to_be_bytes(),
            &(-1_i16).to_be_bytes(),
            &bx(b"avcC", &[avcc]),
        ],
    );
    let stsd = full(b"stsd", 0, 0, &[&1_u32.to_be_bytes(), &avc1]);
    let stts = full(
        b"stts",
        0,
        0,
        &[
            &1_u32.to_be_bytes(),
            &count.to_be_bytes(),
            &TICKS_PER_FRAME.to_be_bytes(),
        ],
    );
    let stsc = full(
        b"stsc",
        0,
        0,
        &[
            &1_u32.to_be_bytes(),
            &1_u32.to_be_bytes(),
            &1_u32.to_be_bytes(),
            &1_u32.to_be_bytes(),
        ],
    );
    let sizes: Vec<u8> = samples
        .iter()
        .flat_map(|s| (s.len() as u32).to_be_bytes())
        .collect();
    let stsz = full(b"stsz", 0, 0, &[&zero4, &count.to_be_bytes(), &sizes]);
    let chunk_offsets = full(
        if large { b"co64" } else { b"stco" },
        0,
        0,
        &[&count.to_be_bytes(), offsets],
    );
    // Every sample is a sync sample, which a table-less stbl says.
    let stbl = bx(b"stbl", &[&stsd, &stts, &stsc, &stsz, &chunk_offsets]);
    let minf = bx(b"minf", &[&vmhd, &dinf, &stbl]);
    let mdia = bx(b"mdia", &[&mdhd, &hdlr, &minf]);
    let trak = bx(b"trak", &[&tkhd, &mdia]);
    bx(b"moov", &[&mvhd, &trak])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An avcC with one SPS and one PPS, and 4-byte NAL lengths.
    fn avcc() -> Vec<u8> {
        let mut avcc = vec![1, 0x4d, 0, 0x1f, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb];
        avcc.extend_from_slice(&[1, 0, 2, 0x68, 0xcc]);
        avcc
    }

    fn sample(fill: u8, len: usize) -> Vec<u8> {
        let mut nal = vec![0x65];
        nal.resize(len, fill);
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&nal);
        out
    }

    #[test]
    fn a_written_track_reads_back_sample_for_sample() {
        let samples = [sample(1, 10), sample(2, 300), sample(3, 1)];
        let refs: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
        let file = write_video(64, 48, &avcc(), &refs, 30).unwrap();
        assert_eq!(&file[4..8], b"ftyp");
        let tracks = read_video_tracks(&file).unwrap();
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!((track.width, track.height), (64, 48));
        assert_eq!(track.avcc, avcc());
        let read: Vec<&[u8]> = track.samples.iter().map(|s| s.data.as_slice()).collect();
        assert_eq!(read, refs);
        assert!(track.samples.iter().all(|s| s.sync));
    }

    #[test]
    fn the_highest_rate_whose_timescale_fits_is_written_and_the_next_is_refused() {
        let samples = [sample(1, 10)];
        let refs: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
        assert_eq!(MAX_FPS, 4_294_967);
        assert_eq!(timescale(MAX_FPS).unwrap(), 4_294_967_000);
        let file = write_video(64, 48, &avcc(), &refs, MAX_FPS).unwrap();
        assert_eq!(read_video_tracks(&file).unwrap()[0].samples.len(), 1);
        for fps in [MAX_FPS + 1, 2_147_483_648, u32::MAX] {
            assert!(timescale(fps).is_err(), "{fps}");
            assert!(write_video(64, 48, &avcc(), &refs, fps).is_err(), "{fps}");
        }
    }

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
    fn a_sample_becomes_annex_b_behind_its_parameter_sets() {
        let track = VideoTrack {
            width: 2,
            height: 2,
            avcc: avcc(),
            samples: vec![],
        };
        assert_eq!(
            track.parameter_sets(),
            [&[0x67, 0xaa, 0xbb][..], &[0x68, 0xcc]]
        );
        let annex_b = track
            .annex_b(&Sample {
                data: sample(9, 3),
                sync: true,
            })
            .unwrap();
        assert_eq!(
            annex_b,
            [0, 0, 0, 1, 0x67, 0xaa, 0xbb, 0, 0, 0, 1, 0x68, 0xcc, 0, 0, 0, 1, 0x65, 9, 9]
        );
        let cut = Sample {
            data: vec![0, 0, 0, 9, 1],
            sync: true,
        };
        assert!(track.annex_b(&cut).is_err());
    }

    #[test]
    fn what_is_not_an_mp4_file_is_refused() {
        assert!(read_video_tracks(b"not an mp4 file").is_err());
        assert!(read_video_tracks(&[0, 0, 0, 200, b'm', b'o', b'o', b'v']).is_err());
    }
}
