// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! vhost-user daemon exposing a virtio-media device (device ID 48).
//!
//! Run, then attach QEMU with the generic vhost-user-device frontend:
//!
//! ```text
//! vhost-device-media --socket-path /tmp/media.sock
//!
//! qemu-system-x86_64 ... \
//!   -object memory-backend-memfd,id=mem,size=4G,share=on -numa node,memdev=mem \
//!   -chardev socket,id=media,path=/tmp/media.sock \
//!   -device vhost-user-test-device-pci,chardev=media,virtio-id=48,num_vqs=2,config_size=40
//! ```

mod backend;
mod event_queue;
mod guest_mem;
mod poller;
mod shmem;

use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use log::info;
use vhost_user_backend::VhostUserDaemon;
use vm_memory::{GuestMemoryAtomic, GuestMemoryMmap};

use backend::MediaBackend;

#[derive(Parser, Debug)]
#[command(version, about = "vhost-user virtio-media device daemon")]
struct Args {
    /// Path of the vhost-user Unix domain socket to listen on.
    #[arg(long)]
    socket_path: String,

    /// Size in MiB of the VIRTIO shared memory region used to map MMAP
    /// buffers into the guest.
    #[arg(long, default_value_t = 256)]
    shm_size_mib: u64,
    
    /// Index of the libcamera camera to expose (as ordered by `cam -l`,
    /// zero-based).
    #[arg(long, default_value_t = 0)]
    camera_index: usize,
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let args = Args::parse();

    let shm_size = args
        .shm_size_mib
        .checked_mul(1024 * 1024)
        .context("shm size overflow")?;

    loop {
        info!(
            "starting vhost-device-media on {} (shm region: {} MiB)",
            args.socket_path, args.shm_size_mib
        );

        let backend = {
            let mut attempt = 0;
            loop {
                match MediaBackend::new(shm_size, args.camera_index) {
                    Ok(b) => break Arc::new(b),
                    Err(e) if attempt < 5 => {
                        attempt += 1;
                        log::warn!("backend creation failed ({e}); retrying ({attempt}/5)");
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    Err(e) => return Err(e).context("backend creation"),
                }
            }
        };

        let mut daemon = VhostUserDaemon::new(
            "vhost-device-media".to_string(),
            backend.clone(),
            GuestMemoryAtomic::<GuestMemoryMmap>::new(GuestMemoryMmap::new()),
        )
        .map_err(|e| anyhow::anyhow!("daemon creation: {e}"))?;

        // Connect session polling to the daemon's epoll loop: sessions
        // register their eventfds here so frame completions reach
        // handle_event as custom (>= SESSION_EVENT_BASE) events.
        let handlers = daemon.get_epoll_handlers();
        backend.poller().set_handler(handlers[0].clone());

        if let Err(e) = daemon.serve(&args.socket_path) {
            log::warn!("front-end connection ended with error: {e}");
        }
        
        // Break the poller reference cycle so this iteration's backend (and
        // its camera) are released before we construct the next one.
        backend.poller().clear();
        drop(daemon);
        drop(backend);
        info!("front-end disconnected; device state reset, listening for new connection");
    }
}
