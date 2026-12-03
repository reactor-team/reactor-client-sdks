//! The few V4L2 structures and requests a capture device needs, from
//! `linux/videodev2.h`, laid out as on a 64-bit Linux.
//!
//! Only the single-planar capture path with memory-mapped buffers is here:
//! query the device, set its format, map its buffers, stream, and dequeue
//! and queue buffers.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const MEMORY_MMAP: u32 = 1;
pub const FIELD_NONE: u32 = 1;

pub const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const CAP_STREAMING: u32 = 0x0400_0000;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;

pub const BUF_FLAG_ERROR: u32 = 0x0000_0040;
pub const BUF_FLAG_TIMESTAMP_MASK: u32 = 0x0000_e000;
pub const BUF_FLAG_TIMESTAMP_MONOTONIC: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// `v4l2_format.fmt`: 200 bytes, aligned as its members holding pointers.
#[repr(C)]
#[derive(Clone, Copy)]
pub union FormatUnion {
    pub pix: PixFormat,
    pub raw: [u8; 200],
    _align: [u64; 25],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Format {
    pub type_: u32,
    pub fmt: FormatUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RequestBuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timeval {
    pub sec: i64,
    pub usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union BufferM {
    pub offset: u32,
    pub userptr: u64,
    pub planes: *mut c_void,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: Timeval,
    pub timecode: Timecode,
    pub sequence: u32,
    pub memory: u32,
    pub m: BufferM,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
}

// The kernel's sizes on a 64-bit Linux; a mismatch would make every request
// below a different one.
const _: () = assert!(size_of::<Capability>() == 104);
const _: () = assert!(size_of::<Format>() == 208);
const _: () = assert!(size_of::<RequestBuffers>() == 20);
const _: () = assert!(size_of::<Buffer>() == 88);

/// A zeroed V4L2 structure, as the kernel expects them before a request.
pub fn zeroed<T: Copy>() -> T {
    // SAFETY: every structure here is plain integers, arrays of them and
    // unions of those (and a raw pointer); all zero bits are valid for each.
    unsafe { std::mem::zeroed() }
}

// The ioctl number layout: generic, and the one powerpc, mips and sparc use.
#[cfg(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
mod ioc {
    pub const WRITE: u64 = 4;
    pub const READ: u64 = 2;
    pub const SIZE_BITS: u64 = 13;
}
#[cfg(not(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
mod ioc {
    pub const WRITE: u64 = 1;
    pub const READ: u64 = 2;
    pub const SIZE_BITS: u64 = 14;
}

const fn request(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << (16 + ioc::SIZE_BITS)) | ((size as u64) << 16) | ((b'V' as u64) << 8) | nr
}

const fn read_write(nr: u64, size: usize) -> u64 {
    request(ioc::READ | ioc::WRITE, nr, size)
}

pub const VIDIOC_QUERYCAP: u64 = request(ioc::READ, 0, size_of::<Capability>());
pub const VIDIOC_S_FMT: u64 = read_write(5, size_of::<Format>());
pub const VIDIOC_REQBUFS: u64 = read_write(8, size_of::<RequestBuffers>());
pub const VIDIOC_QUERYBUF: u64 = read_write(9, size_of::<Buffer>());
pub const VIDIOC_QBUF: u64 = read_write(15, size_of::<Buffer>());
pub const VIDIOC_DQBUF: u64 = read_write(17, size_of::<Buffer>());
pub const VIDIOC_STREAMON: u64 = request(ioc::WRITE, 18, size_of::<i32>());
pub const VIDIOC_STREAMOFF: u64 = request(ioc::WRITE, 19, size_of::<i32>());

/// Sends `request` with `arg` to the device, again when a signal interrupts
/// it.
///
/// # Safety
///
/// `T` must be the structure `request` reads and writes.
pub unsafe fn ioctl<T>(fd: RawFd, request: u64, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: the caller pairs `request` with its structure, which `arg`
        // points to for the length of the call.
        let status = unsafe { libc::ioctl(fd, request as _, arg as *mut T) };
        if status != -1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// `CLOCK_MONOTONIC` now, in nanoseconds: the clock a V4L2 buffer is stamped
/// on when it says so.
pub fn monotonic_now_ns() -> i128 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for the call to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec)
}
