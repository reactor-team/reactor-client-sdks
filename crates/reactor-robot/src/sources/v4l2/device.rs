//! A V4L2 capture device, opened, set to a format, and streaming into
//! memory-mapped buffers.

use std::ffi::{c_void, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::sys::{self, ioctl, zeroed};
use super::{V4l2Error, V4l2PixelFormat};

/// The formats asked of the device, in order: the first one it takes at the
/// requested size is kept. Formats already RGB come first, as they need the
/// least work.
const PREFERRED: [V4l2PixelFormat; 5] = [
    V4l2PixelFormat::Rgb24,
    V4l2PixelFormat::Bgr24,
    V4l2PixelFormat::Yuyv,
    V4l2PixelFormat::Uyvy,
    V4l2PixelFormat::Grey,
];

/// The format a device took.
#[derive(Debug, Clone, Copy)]
pub(super) struct Negotiated {
    pub pixel: V4l2PixelFormat,
    pub width: u32,
    pub height: u32,
    pub bytes_per_line: u32,
}

/// What a dequeued buffer says about its frame.
pub(super) struct Meta {
    /// The driver marked the frame as damaged.
    pub error: bool,
    /// The frame's stamp on `CLOCK_MONOTONIC`, in nanoseconds, when the
    /// driver stamps on that clock.
    pub monotonic_ns: Option<i128>,
}

/// One of the device's buffers, mapped into this process.
struct Mapped {
    ptr: *mut c_void,
    len: usize,
}

// SAFETY: the mapping belongs to the device and is read only by the thread
// that owns the device.
unsafe impl Send for Mapped {}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` are a mapping this value made and owns.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

/// An open, streaming capture device. Dropping it stops the stream, unmaps
/// its buffers and closes it.
pub(super) struct Device {
    // Unmapped before the descriptor closes: fields drop in this order.
    buffers: Vec<Mapped>,
    fd: OwnedFd,
    path: String,
    pub format: Negotiated,
}

impl Device {
    /// Opens the capture device at `path`, sets it to `width` x `height` in
    /// a format of [`PREFERRED`], maps `buffers` buffers and starts it.
    pub fn open(path: &Path, width: u32, height: u32, buffers: u32) -> Result<Self, V4l2Error> {
        let name = path.display().to_string();
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| V4l2Error::Open {
            device: name.clone(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"),
        })?;
        // SAFETY: `c_path` is a NUL-terminated path.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(V4l2Error::Open {
                device: name,
                source: io::Error::last_os_error(),
            });
        }
        // SAFETY: `raw` is a descriptor just opened, owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut device = Self {
            buffers: Vec::new(),
            fd,
            path: name,
            format: Negotiated {
                pixel: V4l2PixelFormat::Rgb24,
                width,
                height,
                bytes_per_line: 0,
            },
        };
        device.check_capture()?;
        device.format = device.negotiate(width, height)?;
        device.map(buffers)?;
        device.stream(true)?;
        Ok(device)
    }

    fn call<T>(&self, call: &'static str, request: u64, arg: &mut T) -> Result<(), V4l2Error> {
        // SAFETY: each caller passes the structure its request names.
        unsafe { ioctl(self.fd.as_raw_fd(), request, arg) }.map_err(|source| V4l2Error::Ioctl {
            device: self.path.clone(),
            call,
            source,
        })
    }

    fn check_capture(&self) -> Result<(), V4l2Error> {
        let mut cap: sys::Capability = zeroed();
        self.call("VIDIOC_QUERYCAP", sys::VIDIOC_QUERYCAP, &mut cap)?;
        let caps = if cap.capabilities & sys::CAP_DEVICE_CAPS != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        let needed = sys::CAP_VIDEO_CAPTURE | sys::CAP_STREAMING;
        if caps & needed != needed {
            return Err(V4l2Error::NotCapture {
                device: self.path.clone(),
            });
        }
        Ok(())
    }

    /// Asks for each format of [`PREFERRED`] in turn, and keeps the first the
    /// device takes at `width` x `height`.
    fn negotiate(&self, width: u32, height: u32) -> Result<Negotiated, V4l2Error> {
        let mut offered = None;
        for pixel in PREFERRED {
            let mut format: sys::Format = zeroed();
            format.type_ = sys::BUF_TYPE_VIDEO_CAPTURE;
            let mut pix: sys::PixFormat = zeroed();
            pix.width = width;
            pix.height = height;
            pix.pixelformat = pixel.fourcc();
            pix.field = sys::FIELD_NONE;
            format.fmt.pix = pix;
            self.call("VIDIOC_S_FMT", sys::VIDIOC_S_FMT, &mut format)?;
            // SAFETY: a capture format's union holds `pix`.
            let took = unsafe { format.fmt.pix };
            offered = Some(took);
            let Some(pixel) = V4l2PixelFormat::from_fourcc(took.pixelformat) else {
                continue;
            };
            if took.width != width || took.height != height {
                continue;
            }
            return Ok(Negotiated {
                pixel,
                width,
                height,
                bytes_per_line: took.bytesperline,
            });
        }
        let offered = offered.expect("PREFERRED is not empty");
        match V4l2PixelFormat::from_fourcc(offered.pixelformat) {
            Some(_) => Err(V4l2Error::SizeUnsupported {
                device: self.path.clone(),
                requested: (width, height),
                offered: (offered.width, offered.height),
            }),
            None => Err(V4l2Error::FormatUnsupported {
                device: self.path.clone(),
                offered: fourcc_name(offered.pixelformat),
            }),
        }
    }

    fn map(&mut self, count: u32) -> Result<(), V4l2Error> {
        let mut request: sys::RequestBuffers = zeroed();
        request.count = count;
        request.type_ = sys::BUF_TYPE_VIDEO_CAPTURE;
        request.memory = sys::MEMORY_MMAP;
        self.call("VIDIOC_REQBUFS", sys::VIDIOC_REQBUFS, &mut request)?;
        if request.count == 0 {
            return Err(V4l2Error::Ioctl {
                device: self.path.clone(),
                call: "VIDIOC_REQBUFS",
                source: io::Error::new(io::ErrorKind::OutOfMemory, "the device gave no buffers"),
            });
        }
        for index in 0..request.count {
            let mut buffer = self.empty_buffer();
            buffer.index = index;
            self.call("VIDIOC_QUERYBUF", sys::VIDIOC_QUERYBUF, &mut buffer)?;
            let len = buffer.length as usize;
            // SAFETY: a memory-mapped buffer's union holds its offset.
            let offset = unsafe { buffer.m.offset };
            // SAFETY: maps the buffer the device just described, read only.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    self.fd.as_raw_fd(),
                    offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(V4l2Error::Ioctl {
                    device: self.path.clone(),
                    call: "mmap",
                    source: io::Error::last_os_error(),
                });
            }
            self.buffers.push(Mapped { ptr, len });
            self.call("VIDIOC_QBUF", sys::VIDIOC_QBUF, &mut buffer)?;
        }
        Ok(())
    }

    fn stream(&self, on: bool) -> Result<(), V4l2Error> {
        let mut kind = sys::BUF_TYPE_VIDEO_CAPTURE as i32;
        if on {
            self.call("VIDIOC_STREAMON", sys::VIDIOC_STREAMON, &mut kind)
        } else {
            self.call("VIDIOC_STREAMOFF", sys::VIDIOC_STREAMOFF, &mut kind)
        }
    }

    fn empty_buffer(&self) -> sys::Buffer {
        let mut buffer: sys::Buffer = zeroed();
        buffer.type_ = sys::BUF_TYPE_VIDEO_CAPTURE;
        buffer.memory = sys::MEMORY_MMAP;
        buffer
    }

    /// Waits up to `timeout_ms` for a frame; `false` when none came.
    pub fn wait(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let status = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if status < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::Interrupted => Ok(false),
                _ => Err(error),
            };
        }
        if poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the device stopped streaming",
            ));
        }
        Ok(status > 0)
    }

    /// Takes the next filled buffer, hands its bytes to `read`, and gives the
    /// buffer back to the device. `Ok(false)` when no buffer was filled.
    pub fn next(&mut self, read: impl FnOnce(&[u8], Meta)) -> Result<bool, V4l2Error> {
        let mut buffer = self.empty_buffer();
        // SAFETY: DQBUF takes a `v4l2_buffer`.
        if let Err(source) = unsafe { ioctl(self.fd.as_raw_fd(), sys::VIDIOC_DQBUF, &mut buffer) } {
            if source.kind() == io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(V4l2Error::Ioctl {
                device: self.path.clone(),
                call: "VIDIOC_DQBUF",
                source,
            });
        }
        if let Some(mapped) = self.buffers.get(buffer.index as usize) {
            let used = (buffer.bytesused as usize).min(mapped.len);
            // SAFETY: the device filled `used` bytes of this mapping, and
            // leaves it alone until the buffer is queued again below.
            let bytes = unsafe { std::slice::from_raw_parts(mapped.ptr as *const u8, used) };
            let monotonic =
                buffer.flags & sys::BUF_FLAG_TIMESTAMP_MASK == sys::BUF_FLAG_TIMESTAMP_MONOTONIC;
            let stamped = buffer.timestamp.sec != 0 || buffer.timestamp.usec != 0;
            read(
                bytes,
                Meta {
                    error: buffer.flags & sys::BUF_FLAG_ERROR != 0,
                    monotonic_ns: (monotonic && stamped).then(|| {
                        i128::from(buffer.timestamp.sec) * 1_000_000_000
                            + i128::from(buffer.timestamp.usec) * 1_000
                    }),
                },
            );
        }
        let mut requeue = self.empty_buffer();
        requeue.index = buffer.index;
        self.call("VIDIOC_QBUF", sys::VIDIOC_QBUF, &mut requeue)?;
        Ok(true)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Stopping fails only on a device already gone; nothing to undo then.
        let _ = self.stream(false);
    }
}

/// A fourcc as its four characters, for an error message.
fn fourcc_name(fourcc: u32) -> String {
    fourcc
        .to_le_bytes()
        .iter()
        .map(|b| match b {
            0x20..=0x7e => *b as char,
            _ => '?',
        })
        .collect()
}
