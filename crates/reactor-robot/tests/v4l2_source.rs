//! The V4L2 source: each format a device may send converts to RGB8, and,
//! on Linux, a device opens at the size asked and its frames reach a capture
//! with the frame's own stamp.
//!
//! The conversion runs everywhere, on frames built from known values: the
//! BT.601 colour bars a camera sends as YUYV or UYVY, and the same bars as
//! RGB24, BGR24 and GREY. The device test needs a camera, real or a
//! `v4l2loopback` device being fed, named in `REACTOR_V4L2_DEVICE` with its
//! size in `REACTOR_V4L2_SIZE` (`640x480`); without it, it does nothing.

use reactor_robot::sources::{convert_to_rgb8, ConvertError, V4l2PixelFormat};

/// BT.601 limited-range colour bars at 100%: (Y, Cb, Cr) and the RGB they
/// stand for. White, yellow, cyan, green, magenta, red, blue, black.
const BARS: [([u8; 3], [u8; 3]); 8] = [
    ([235, 128, 128], [255, 255, 255]),
    ([210, 16, 146], [255, 255, 0]),
    ([170, 166, 16], [0, 255, 255]),
    ([145, 54, 34], [0, 255, 0]),
    ([106, 202, 222], [255, 0, 255]),
    ([81, 90, 240], [255, 0, 0]),
    ([41, 240, 110], [0, 0, 255]),
    ([16, 128, 128], [0, 0, 0]),
];

/// The bars as one row, two pixels per bar, in `format`.
fn bars_row(format: V4l2PixelFormat) -> Vec<u8> {
    let mut row = Vec::new();
    for ([y, u, v], rgb) in BARS {
        match format {
            V4l2PixelFormat::Yuyv => row.extend_from_slice(&[y, u, y, v]),
            V4l2PixelFormat::Uyvy => row.extend_from_slice(&[u, y, v, y]),
            V4l2PixelFormat::Rgb24 => {
                row.extend_from_slice(&rgb);
                row.extend_from_slice(&rgb);
            }
            V4l2PixelFormat::Bgr24 => {
                let bgr = [rgb[2], rgb[1], rgb[0]];
                row.extend_from_slice(&bgr);
                row.extend_from_slice(&bgr);
            }
            V4l2PixelFormat::Grey => row.extend_from_slice(&[y, y]),
        }
    }
    row
}

/// The bars as RGB8, two pixels per bar, repeated for `rows` rows.
fn bars_rgb(rows: usize) -> Vec<u8> {
    let row: Vec<u8> = BARS
        .iter()
        .flat_map(|(_, rgb)| rgb.iter().chain(rgb.iter()).copied())
        .collect();
    row.repeat(rows)
}

fn assert_close(actual: &[u8], expected: &[u8], tolerance: u8) {
    assert_eq!(actual.len(), expected.len());
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            a.abs_diff(*e) <= tolerance,
            "byte {i} (pixel {}, channel {}): {a}, expected {e}",
            i / 3,
            i % 3
        );
    }
}

#[test]
fn yuyv_colour_bars_convert_to_their_rgb() {
    let src = bars_row(V4l2PixelFormat::Yuyv).repeat(2);
    let mut rgb = Vec::new();
    convert_to_rgb8(V4l2PixelFormat::Yuyv, 16, 2, 0, &src, &mut rgb).unwrap();
    assert_close(&rgb, &bars_rgb(2), 2);
}

#[test]
fn uyvy_colour_bars_convert_to_their_rgb() {
    let src = bars_row(V4l2PixelFormat::Uyvy).repeat(2);
    let mut rgb = Vec::new();
    convert_to_rgb8(V4l2PixelFormat::Uyvy, 16, 2, 0, &src, &mut rgb).unwrap();
    assert_close(&rgb, &bars_rgb(2), 2);
}

#[test]
fn rgb24_is_copied_and_bgr24_swapped() {
    let mut rgb = Vec::new();
    let src = bars_row(V4l2PixelFormat::Rgb24);
    convert_to_rgb8(V4l2PixelFormat::Rgb24, 16, 1, 0, &src, &mut rgb).unwrap();
    assert_eq!(rgb, bars_rgb(1));

    let src = bars_row(V4l2PixelFormat::Bgr24);
    convert_to_rgb8(V4l2PixelFormat::Bgr24, 16, 1, 0, &src, &mut rgb).unwrap();
    assert_eq!(rgb, bars_rgb(1));
}

#[test]
fn grey_gives_a_grey_image() {
    let mut rgb = Vec::new();
    convert_to_rgb8(V4l2PixelFormat::Grey, 3, 1, 0, &[0, 128, 255], &mut rgb).unwrap();
    assert_eq!(rgb, [0, 0, 0, 128, 128, 128, 255, 255, 255]);
}

#[test]
fn padded_rows_skip_their_padding() {
    // Two rows of two RGB24 pixels, each row padded to 8 bytes; the last row
    // carries no padding.
    let src = [1, 2, 3, 4, 5, 6, 0xEE, 0xEE, 7, 8, 9, 10, 11, 12];
    let mut rgb = Vec::new();
    convert_to_rgb8(V4l2PixelFormat::Rgb24, 2, 2, 8, &src, &mut rgb).unwrap();
    assert_eq!(rgb, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
}

#[test]
fn an_odd_width_takes_its_last_pixel_from_the_last_pair() {
    // Three pixels: white and white, then black from a pair whose second
    // pixel falls past the row.
    let src = [235, 128, 235, 128, 16, 128, 99, 128];
    let mut rgb = Vec::new();
    convert_to_rgb8(V4l2PixelFormat::Yuyv, 3, 1, 0, &src, &mut rgb).unwrap();
    assert_eq!(rgb, [255, 255, 255, 255, 255, 255, 0, 0, 0]);
}

#[test]
fn a_short_frame_is_refused_and_leaves_the_output_alone() {
    let mut rgb = vec![7; 3];
    let error = convert_to_rgb8(V4l2PixelFormat::Yuyv, 4, 2, 0, &[0; 12], &mut rgb).unwrap_err();
    assert_eq!(
        error,
        ConvertError::Short {
            needed: 16,
            actual: 12
        }
    );
    assert_eq!(rgb, [7; 3]);
}

#[test]
fn a_stride_shorter_than_a_row_and_an_empty_frame_are_refused() {
    let mut rgb = Vec::new();
    assert_eq!(
        convert_to_rgb8(V4l2PixelFormat::Rgb24, 4, 1, 6, &[0; 12], &mut rgb),
        Err(ConvertError::ShortLine {
            format: V4l2PixelFormat::Rgb24,
            bytes_per_line: 6,
            needed: 12
        })
    );
    assert_eq!(
        convert_to_rgb8(V4l2PixelFormat::Grey, 0, 1, 0, &[], &mut rgb),
        Err(ConvertError::Empty {
            width: 0,
            height: 1
        })
    );
}

#[test]
fn fourcc_codes_round_trip() {
    for format in [
        V4l2PixelFormat::Rgb24,
        V4l2PixelFormat::Bgr24,
        V4l2PixelFormat::Yuyv,
        V4l2PixelFormat::Uyvy,
        V4l2PixelFormat::Grey,
    ] {
        assert_eq!(V4l2PixelFormat::from_fourcc(format.fourcc()), Some(format));
    }
    assert_eq!(V4l2PixelFormat::Yuyv.fourcc(), u32::from_le_bytes(*b"YUYV"));
    assert_eq!(
        V4l2PixelFormat::from_fourcc(u32::from_le_bytes(*b"MJPG")),
        None
    );
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn a_device_s_frames_reach_a_capture_with_their_own_stamp() {
    use std::time::{Duration, Instant};

    use reactor_robot::sources;
    use reactor_robot::{Clock, PixelFormat};

    let Ok(device) = std::env::var("REACTOR_V4L2_DEVICE") else {
        eprintln!("REACTOR_V4L2_DEVICE is not set; no device to read");
        return;
    };
    let size = std::env::var("REACTOR_V4L2_SIZE").unwrap_or_else(|_| "640x480".into());
    let (width, height) = size.split_once('x').expect("REACTOR_V4L2_SIZE is WxH");
    let (width, height): (u32, u32) = (width.parse().unwrap(), height.parse().unwrap());

    let source = sources::v4l2(&device, width, height)
        .max_age_ms(1_000)
        .open()
        .unwrap();
    assert_eq!((source.width(), source.height()), (width, height));
    let mut read = source.reader();
    drop(source);

    let opened_us = Clock::new().now_us();
    let deadline = Instant::now() + Duration::from_secs(5);
    let frame = loop {
        if let Some(frame) = read() {
            break frame;
        }
        assert!(Instant::now() < deadline, "no frame from {device} in 5 s");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!((frame.width, frame.height), (width, height));
    assert_eq!(frame.format, PixelFormat::Rgb8);
    assert_eq!(frame.data.len(), (width * height * 3) as usize);
    let stamp = frame
        .capture_time_us
        .expect("the frame keeps its own stamp");
    assert!(stamp <= Clock::new().now_us());
    assert!(
        stamp >= opened_us - 1_000_000,
        "stamped long before the device opened"
    );
}
