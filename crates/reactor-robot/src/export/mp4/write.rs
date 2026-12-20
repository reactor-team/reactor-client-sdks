//! Writing one H.264 track of samples at a constant rate, under a timescale
//! checked to fit the file.

use super::{error, Mp4Error};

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
    use crate::export::mp4::read_video_tracks;
    use crate::export::mp4::tests::{avcc, sample};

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
}
