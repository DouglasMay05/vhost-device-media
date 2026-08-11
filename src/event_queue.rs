// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! `VirtioMediaEventQueue` implementation over the eventq vring (queue 1).
//!
//! The guest driver pre-populates the eventq with device-writable descriptors.
//! Sending an event pops one available chain, serializes the event into it,
//! and pushes it to the used ring.

use std::sync::{Arc, Mutex};

use log::{error, warn};
use vhost_user_backend::{VringRwLock, VringT};
use virtio_media::io::WriteToDescriptorChain;
use virtio_media::protocol::V4l2Event;
use virtio_media::VirtioMediaEventQueue;
use virtio_queue::{QueueOwnedT, QueueT};
use vm_memory::{Bytes, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};

type Gm = GuestMemoryAtomic<GuestMemoryMmap>;

/// Cloneable proxy filled in once the vrings are live.
#[derive(Clone, Default)]
pub struct EventQueueProxy {
    inner: Arc<Mutex<Option<(VringRwLock<Gm>, Gm)>>>,
}

impl EventQueueProxy {
    /// Bind the proxy to the live eventq vring and guest memory. Idempotent.
    pub fn bind(&self, vring: VringRwLock<Gm>, mem: Gm) {
        let mut guard = self.inner.lock().unwrap();
        if guard.is_none() {
            *guard = Some((vring, mem));
        }
    }

    /// Drop the binding (device reset / disconnect).
    #[allow(dead_code)]
    pub fn unbind(&self) {
        *self.inner.lock().unwrap() = None;
    }
}

impl VirtioMediaEventQueue for EventQueueProxy {
    fn send_event(&mut self, event: V4l2Event) {
        let guard = self.inner.lock().unwrap();
        let Some((vring, mem)) = guard.as_ref() else {
            warn!("dropping event: eventq not bound yet");
            return;
        };

        // Serialize the event first.
        let mut buf: Vec<u8> = Vec::new();
        let res = match event {
            V4l2Event::Error(e) => WriteToDescriptorChain::write_obj(&mut buf, e),
            V4l2Event::DequeueBuffer(e) => WriteToDescriptorChain::write_obj(&mut buf, e),
            V4l2Event::Event(e) => WriteToDescriptorChain::write_obj(&mut buf, e),
        };
        if res.is_err() {
            error!("failed to serialize V4L2 event");
            return;
        }

        let atomic_mem = mem.memory();
        let mut state = vring.get_mut();
        let queue = state.get_queue_mut();
        let Ok(mut avail) = queue.iter(atomic_mem.clone()) else {
            error!("failed to iterate eventq");
            return;
        };
        let Some(chain) = avail.next() else {
            // The guest gives us a fixed pool of event descriptors; if it is
            // exhausted we have to drop (matches crosvm behavior of waiting;
            // v0 drops with a warning instead of blocking the daemon).
            warn!("dropping event: no descriptor available in eventq");
            return;
        };

        let head = chain.head_index();
        let mem_view = chain.memory();
        let mut written = 0usize;
        for desc in chain.clone().writable() {
            if written >= buf.len() {
                break;
            }
            let end = std::cmp::min(buf.len(), written + desc.len() as usize);
            match mem_view.write_slice(&buf[written..end], desc.addr()) {
                Ok(()) => written = end,
                Err(e) => {
                    error!("failed to write event to guest memory: {e}");
                    return;
                }
            }
        }
        drop(avail);

        if written < buf.len() {
            warn!("event truncated: {written}/{} bytes", buf.len());
        }
        if let Err(e) = queue.add_used(&*atomic_mem, head, written as u32) {
            error!("failed to push event to used ring: {e}");
            return;
        }
        drop(state);
        if let Err(e) = vring.signal_used_queue() {
            error!("failed to signal eventq: {e}");
        }
    }
}
