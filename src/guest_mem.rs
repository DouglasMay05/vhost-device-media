// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! `VirtioMediaGuestMemoryMapper` over the vhost-user guest memory table.
//!
//! Devices that support USERPTR buffers (e.g. the libcamera-backed capture
//! device) need linear host-side views of sparse guest-physical SG lists.
//! v0 strategy: copy-in on mapping creation, copy-out on drop. This is
//! correct for both directions at the cost of a memcpy; a zero-copy fast
//! path for physically-contiguous SG lists can be added later.

use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context};
use virtio_media::protocol::SgEntry;
use virtio_media::{GuestMemoryRange, VirtioMediaGuestMemoryMapper};
use vm_memory::{Bytes, GuestAddress, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};

type Gm = GuestMemoryAtomic<GuestMemoryMmap>;

/// Late-bound handle to the guest memory table (set on `update_memory`).
#[derive(Clone, Default)]
pub struct GuestMemHandle(Arc<Mutex<Option<Gm>>>);

impl GuestMemHandle {
    pub fn set(&self, mem: Gm) {
        *self.0.lock().unwrap() = Some(mem);
    }

    pub fn get(&self) -> Option<Gm> {
        self.0.lock().unwrap().clone()
    }
}

/// Linear host view of a sparse guest memory range, with write-back on drop.
pub struct SparseGuestMapping {
    mem: Gm,
    sgs: Vec<SgEntry>,
    data: Vec<u8>,
}

impl GuestMemoryRange for SparseGuestMapping {
    fn as_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.data.as_mut_ptr()
    }
}

impl Drop for SparseGuestMapping {
    fn drop(&mut self) {
        // Write the linear view back into the sparse guest ranges.
        let mem = self.mem.memory();
        let mut cursor = 0usize;
        for sg in &self.sgs {
            let len = sg.len as usize;
            if let Err(e) = mem.write_slice(&self.data[cursor..cursor + len], GuestAddress(sg.start))
            {
                log::error!(
                    "write-back to guest range {:#x}+{:#x} failed: {e}",
                    sg.start,
                    sg.len
                );
                return;
            }
            cursor += len;
        }
    }
}

/// Mapper implementation handed to the media device.
#[derive(Clone, Default)]
pub struct VuGuestMemoryMapper {
    mem: GuestMemHandle,
}

impl VuGuestMemoryMapper {
    pub fn new(mem: GuestMemHandle) -> Self {
        Self { mem }
    }
}

impl VirtioMediaGuestMemoryMapper for VuGuestMemoryMapper {
    type GuestMemoryMapping = SparseGuestMapping;

    fn new_mapping(&self, sgs: Vec<SgEntry>) -> anyhow::Result<SparseGuestMapping> {
        let mem = self
            .mem
            .get()
            .ok_or_else(|| anyhow!("guest memory not yet available"))?;
        let total: usize = sgs.iter().map(|sg| sg.len as usize).sum();
        let mut data = vec![0u8; total];

        {
            let view = mem.memory();
            let mut cursor = 0usize;
            for sg in &sgs {
                let len = sg.len as usize;
                view.read_slice(&mut data[cursor..cursor + len], GuestAddress(sg.start))
                    .with_context(|| {
                        format!("copy-in from guest range {:#x}+{:#x}", sg.start, sg.len)
                    })?;
                cursor += len;
            }
        }

        Ok(SparseGuestMapping { mem, sgs, data })
    }
}
