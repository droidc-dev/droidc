//! The udmabuf interface (`linux/udmabuf.h`) and which of its requests the stand-in can answer.

/// The device lavapipe opens.
pub const DEVICE: &[u8] = b"/dev/udmabuf";

/// `UDMABUF_CREATE`: `_IOW('u', 0x42, struct udmabuf_create)`.
pub const CREATE: libc::c_ulong = 0x4018_7542;
/// `UDMABUF_CREATE_LIST`: `_IOW('u', 0x43, struct udmabuf_create_list)`.
pub const CREATE_LIST: libc::c_ulong = 0x4008_7543;
/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`: `_IOWR('b', 2, struct dma_buf_export_sync_file)`.
pub const EXPORT_SYNC_FILE: libc::c_ulong = 0xc008_6202;
/// `UDMABUF_FLAGS_CLOEXEC`.
pub const FLAGS_CLOEXEC: u32 = 1;

/// What a marker file holds. An `ioctl` reads it back to tell a marker from every other file.
pub const MAGIC: &[u8; 16] = b"droidc-udmabuf\0\x01";

/// `struct udmabuf_create`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Create {
    pub memfd: u32,
    pub flags: u32,
    pub offset: u64,
    pub size: u64,
}

/// `struct udmabuf_create_item`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub memfd: u32,
    pub pad: u32,
    pub offset: u64,
    pub size: u64,
}

/// The fixed part of `struct udmabuf_create_list`; `count` [`Item`]s follow it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListHead {
    pub flags: u32,
    pub count: u32,
}

/// `struct dma_buf_export_sync_file`: `fd` is the answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportSyncFile {
    pub flags: u32,
    pub fd: i32,
}

/// Why an open failed with `errno` when the device is missing or closed to this process, the
/// cases the stand-in is for. Any other failure (`EMFILE`, `ENOMEM`...) is the caller's to see.
pub fn unavailable(errno: i32) -> bool {
    matches!(
        errno,
        libc::ENOENT | libc::EACCES | libc::EPERM | libc::ENXIO | libc::ENODEV
    )
}

/// Whether a request for `size` bytes at `offset` of a memfd `len` bytes long is the whole memfd,
/// the only request a duplicate of the memfd answers truthfully.
///
/// The kernel wants whole pages, so a length that is not a multiple of `page` is refused as it
/// would be there (`page` is a power of two).
pub fn whole(offset: u64, size: u64, len: u64, page: u64) -> bool {
    offset == 0 && size != 0 && size == len && size & (page - 1) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structs_match_the_kernels_layout() {
        assert_eq!(std::mem::size_of::<Create>(), 24);
        assert_eq!(std::mem::size_of::<Item>(), 24);
        assert_eq!(std::mem::size_of::<ListHead>(), 8);
        // _IOW('u', nr, T) = dir(1) << 30 | size << 16 | 'u' << 8 | nr
        let iow = |nr: libc::c_ulong, size: libc::c_ulong| {
            1 << 30 | size << 16 | (b'u' as libc::c_ulong) << 8 | nr
        };
        assert_eq!(CREATE, iow(0x42, 24));
        assert_eq!(CREATE_LIST, iow(0x43, 8));
        assert_eq!(std::mem::size_of::<ExportSyncFile>(), 8);
        // _IOWR('b', 2, T)
        assert_eq!(
            EXPORT_SYNC_FILE,
            3 << 30 | 8 << 16 | (b'b' as libc::c_ulong) << 8 | 2
        );
    }

    #[test]
    fn only_a_missing_or_forbidden_device_is_replaced() {
        for e in [
            libc::ENOENT,
            libc::EACCES,
            libc::EPERM,
            libc::ENXIO,
            libc::ENODEV,
        ] {
            assert!(unavailable(e));
        }
        for e in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::EINTR] {
            assert!(!unavailable(e));
        }
    }

    #[test]
    fn only_the_whole_memfd_can_be_handed_out() {
        assert!(whole(0, 8192, 8192, 4096));
        assert!(!whole(4096, 4096, 8192, 4096), "a window into the memfd");
        assert!(!whole(0, 4096, 8192, 4096), "the first part of the memfd");
        assert!(!whole(0, 100, 100, 4096), "not whole pages");
        assert!(!whole(0, 0, 0, 4096));
    }
}
