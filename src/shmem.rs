// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! Host memory mapper backed by the vhost-user SHMEM_MAP/SHMEM_UNMAP backend
//! requests (VHOST_USER_PROTOCOL_F_SHMEM).
//!
//! `MmapMappingManager` in the `virtio-media` crate intentionally allows
//! *buffer offset ranges* to overlap (V4L2's 32-bit mmap-offset trick), and it
//! treats whatever `add_mapping` returns as the authoritative guest shm
//! offset. The QEMU front-end however rejects overlapping SHMEM_MAP requests.
//! We therefore run our own non-overlapping, page-aligned first-fit allocator
//! over the VIRTIO Shared Memory Region and return the offsets we actually
//! mapped at.

use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex};

use log::{debug, error, warn};
use vhost::vhost_user::message::{VhostUserMMap, VhostUserMMapFlags};
use vhost::vhost_user::{Backend, VhostUserFrontendReqHandler};
use virtio_media::VirtioMediaHostMemoryMapper;

const PAGE_SIZE: u64 = 4096;

/// The shmid of the region carrying MMAP buffers. virtio-media defines a
/// single shared memory region.
pub const MEDIA_SHMEM_ID: u8 = 0;

fn page_align_up(v: u64) -> u64 {
    v.div_ceil(PAGE_SIZE) * PAGE_SIZE
}

/// First-fit, page-granular offset allocator over `[0, size)`.
#[derive(Debug)]
struct OffsetAllocator {
    size: u64,
    /// offset -> length of live allocations, sorted by offset.
    allocs: BTreeMap<u64, u64>,
}

impl OffsetAllocator {
    fn new(size: u64) -> Self {
        Self {
            size,
            allocs: BTreeMap::new(),
        }
    }

    fn alloc(&mut self, len: u64) -> Option<u64> {
        let len = page_align_up(len);
        if len == 0 || len > self.size {
            return None;
        }
        let mut cursor = 0u64;
        for (&off, &alen) in self.allocs.iter() {
            if off.checked_sub(cursor).is_some_and(|gap| gap >= len) {
                break;
            }
            cursor = page_align_up(off + alen);
        }
        if cursor + len <= self.size {
            self.allocs.insert(cursor, len);
            Some(cursor)
        } else {
            None
        }
    }

    /// Returns the allocation length if `offset` was live.
    fn free(&mut self, offset: u64) -> Option<u64> {
        self.allocs.remove(&offset)
    }
}

/// Late-bound handle to the vhost-user backend request channel.
///
/// The channel only exists once the front-end has sent
/// `VHOST_USER_SET_BACKEND_REQ_FD`, which happens after device construction,
/// so the device holds this proxy and we fill it in from
/// `VhostUserBackendMut::set_backend_req_fd`.
#[derive(Clone, Default)]
pub struct BackendHandle(Arc<Mutex<Option<Backend>>>);

impl BackendHandle {
    pub fn set(&self, backend: Backend) {
        *self.0.lock().unwrap() = Some(backend);
    }
}

/// `VirtioMediaHostMemoryMapper` implementation that forwards mappings to the
/// vhost-user front-end via SHMEM_MAP/SHMEM_UNMAP.
pub struct VhostUserShmemMapper {
    backend: BackendHandle,
    alloc: OffsetAllocator,
    region_size: u64,
}

impl VhostUserShmemMapper {
    pub fn new(backend: BackendHandle, region_size: u64) -> Self {
        Self {
            backend,
            alloc: OffsetAllocator::new(region_size),
            region_size,
        }
    }

    #[allow(dead_code)]
    pub fn region_size(&self) -> u64 {
        self.region_size
    }
}

impl VirtioMediaHostMemoryMapper for VhostUserShmemMapper {
    fn add_mapping(
        &mut self,
        buffer: BorrowedFd,
        length: u64,
        offset: u64,
        rw: bool,
    ) -> Result<u64, i32> {
        // `offset` is the (possibly overlapping) offset chosen by
        // MmapMappingManager; we ignore it for placement and only log it.
        let guard = self.backend.0.lock().unwrap();
        let Some(backend) = guard.as_ref() else {
            error!("SHMEM_MAP requested before backend request channel was set");
            return Err(libc::ENODEV);
        };

        let shm_offset = self.alloc.alloc(length).ok_or_else(|| {
            warn!(
                "shm region exhausted: cannot place mapping of {length} bytes \
                 (region size {})",
                self.region_size
            );
            libc::ENOMEM
        })?;
        
        let aligned_len = page_align_up(length);

        let mut flags = VhostUserMMapFlags::empty();
        if rw {
            flags |= VhostUserMMapFlags::WRITABLE;
        }
        let req = VhostUserMMap {
            shmid: MEDIA_SHMEM_ID,
            padding: Default::default(),
            fd_offset: 0,
            shm_offset,
            len: aligned_len,
            flags: flags.bits(),
        };

        match backend.shmem_map(&req, &buffer.as_raw_fd()) {
            Ok(_) => {
                debug!(
                    "SHMEM_MAP ok: mgr_offset={offset:#x} -> shm_offset={shm_offset:#x} \
                     len={length:#x} rw={rw}"
                );
                Ok(shm_offset)
            }
            Err(e) => {
                error!("SHMEM_MAP failed: {e}");
                self.alloc.free(shm_offset);
                Err(libc::EIO)
            }
        }
    }

    fn remove_mapping(&mut self, shm_offset: u64) -> Result<(), i32> {
        let guard = self.backend.0.lock().unwrap();
        let Some(backend) = guard.as_ref() else {
            return Err(libc::ENODEV);
        };

        let Some(len) = self.alloc.free(shm_offset) else {
            warn!("SHMEM_UNMAP for unknown shm_offset {shm_offset:#x}");
            return Err(libc::EINVAL);
        };

        let req = VhostUserMMap {
            shmid: MEDIA_SHMEM_ID,
            padding: Default::default(),
            fd_offset: 0,
            shm_offset,
            len,
            flags: 0,
        };

        match backend.shmem_unmap(&req) {
            Ok(_) => {
                debug!("SHMEM_UNMAP ok: shm_offset={shm_offset:#x} len={len:#x}");
                Ok(())
            }
            Err(e) => {
                error!("SHMEM_UNMAP failed: {e}");
                Err(libc::EIO)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_no_overlap_and_recycle() {
        let mut a = OffsetAllocator::new(1 << 20);
        let o1 = a.alloc(5000).unwrap(); // rounds to 8192
        let o2 = a.alloc(4096).unwrap();
        assert_eq!(o1, 0);
        assert_eq!(o2, 8192);
        assert_eq!(a.free(o1), Some(8192));
        // First-fit reuses the freed hole.
        let o3 = a.alloc(4096).unwrap();
        assert_eq!(o3, 0);
    }

    #[test]
    fn alloc_exhaustion() {
        let mut a = OffsetAllocator::new(8192);
        assert!(a.alloc(8192).is_some());
        assert!(a.alloc(1).is_none());
    }
}
