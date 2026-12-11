//! Just enough MP4 to move H.264 samples from one file to another, without
//! decoding them: read the video tracks of a step's `inputs.mp4`, and write
//! one track of samples, one after another at a constant rate.
//!
//! Only H.264 in `avc1` sample entries is read; a step saved in another
//! codec is refused, as the runtime saves H.264 unless its model asks for
//! H.265.

mod read;
mod write;

pub use read::read_video_tracks;
pub use write::{timescale, write_video, MAX_FPS};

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

#[cfg(test)]
mod tests {
    use super::*;

    /// An avcC with one SPS and one PPS, and 4-byte NAL lengths.
    pub(super) fn avcc() -> Vec<u8> {
        let mut avcc = vec![1, 0x4d, 0, 0x1f, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb];
        avcc.extend_from_slice(&[1, 0, 2, 0x68, 0xcc]);
        avcc
    }

    pub(super) fn sample(fill: u8, len: usize) -> Vec<u8> {
        let mut nal = vec![0x65];
        nal.resize(len, fill);
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&nal);
        out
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
}
