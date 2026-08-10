// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! vhost-user backend for virtio-media (device ID 48).
//!
//! Queue layout per the virtio-media spec:
//!   queue 0: commandq (driver -> device commands, device writes responses)
//!   queue 1: eventq   (device -> driver events on pre-posted descriptors)

use std::io::{Cursor, ErrorKind};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::sync::{Arc, Mutex};

use log::{debug, error, info, trace, warn};
use vhost::vhost_user::message::{VhostUserProtocolFeatures, VhostUserShMemConfig, VhostUserVirtioFeatures};
use vhost::vhost_user::Backend;
use vhost_user_backend::{VhostUserBackend, VringRwLock, VringT};
use virtio_bindings::bindings::virtio_config::VIRTIO_F_VERSION_1;
use virtio_media::devices::CaptureDevice;
use virtio_media::protocol::VirtioMediaDeviceConfig;
use virtio_media::VirtioMediaDevice;
use virtio_media::VirtioMediaDeviceRunner;
use virtio_media_libcamera::LibcameraBackend;
use virtio_queue::{QueueOwnedT, QueueT};
use vm_memory::{Bytes, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{EventConsumer, EventNotifier};

use crate::event_queue::EventQueueProxy;
use crate::guest_mem::{GuestMemHandle, VuGuestMemoryMapper};
use crate::poller::{DaemonPoller, SESSION_EVENT_BASE};
use crate::shmem::{BackendHandle, VhostUserShmemMapper};

type Gm = GuestMemoryAtomic<GuestMemoryMmap>;

const COMMAND_Q: u16 = 0;
const EVENT_Q: u16 = 1;
const NUM_QUEUES: usize = 2;
const QUEUE_SIZE: usize = 256;

/// V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING
const DEVICE_CAPS_CAPTURE_STREAMING: u32 = 0x0000_0001 | 0x0400_0000;
/// VFL_TYPE_VIDEO
const DEVICE_TYPE_VIDEO: u32 = 0;

/// Reader/Writer types used for command dispatch. Commands and their
/// responses are small, so we gather/scatter through owned buffers.
type CmdReader = Cursor<Vec<u8>>;
type CmdWriter = Vec<u8>;

type MediaDevice = CaptureDevice<
    LibcameraBackend,
    VuGuestMemoryMapper,
    EventQueueProxy,
    VhostUserShmemMapper,
>;
type MediaRunner = VirtioMediaDeviceRunner<CmdReader, CmdWriter, MediaDevice, DaemonPoller>;

pub struct MediaBackend {
    mem: GuestMemHandle,
    backend_handle: BackendHandle,
    event_queue: EventQueueProxy,
    runner: Arc<Mutex<MediaRunner>>,
    poller: DaemonPoller,
    config: VirtioMediaDeviceConfig,
    shm_size: u64,
}

impl MediaBackend {
    pub fn new(shm_size: u64, camera_index: usize) -> anyhow::Result<Self> {
        let mem = GuestMemHandle::default();
        let backend_handle = BackendHandle::default();
        let event_queue = EventQueueProxy::default();

        let mapper = VhostUserShmemMapper::new(backend_handle.clone(), shm_size);
        let poller = DaemonPoller::default();
        let guest_mem = VuGuestMemoryMapper::new(mem.clone());
        let capture_backend = LibcameraBackend::new(camera_index)
            .map_err(|e| anyhow::anyhow!("libcamera backend: {e}"))?;
        let device =
            CaptureDevice::new(event_queue.clone(), guest_mem, mapper, capture_backend)
                .map_err(|e| anyhow::anyhow!("capture device creation: {e}"))?;
        let runner = Arc::new(Mutex::new(VirtioMediaDeviceRunner::new(device, poller.clone())));

        let mut card = [0u8; 32];
        let name = b"vhost-device-media";
        card[..name.len()].copy_from_slice(name);

        Ok(Self {
            mem,
            backend_handle,
            event_queue,
            runner,
            poller,
            config: VirtioMediaDeviceConfig {
                device_caps: DEVICE_CAPS_CAPTURE_STREAMING,
                device_type: DEVICE_TYPE_VIDEO,
                card,
            },
            shm_size,
        })
    }

    /// Handle to the session poller, so `main` can connect it to the epoll
    /// loop once the daemon (and thus its `VringEpollHandler`) exists.
    pub fn poller(&self) -> DaemonPoller {
        self.poller.clone()
    }

    fn process_command_queue(&self, vring: &VringRwLock<Gm>) -> std::io::Result<()> {
        loop {
            let chains: Vec<_> = {
                let mut state = vring.get_mut();
                let queue = state.get_queue_mut();
                let mem = match self.mem_view() {
                    Some(m) => m,
                    None => return Ok(()),
                };
                let Ok(iter) = queue.iter(mem.memory()) else {
                    return Err(std::io::Error::new(
                        ErrorKind::Other,
                        "failed to iterate commandq",
                    ));
                };
                iter.collect()
            };

            if chains.is_empty() {
                return Ok(());
            }

            for chain in chains {
                let head = chain.head_index();
                let mem = chain.memory();

                // Gather the device-readable part of the chain.
                let mut cmd_bytes: Vec<u8> = Vec::new();
                for desc in chain.clone().readable() {
                    let start = cmd_bytes.len();
                    cmd_bytes.resize(start + desc.len() as usize, 0);
                    mem.read_slice(&mut cmd_bytes[start..], desc.addr())
                        .map_err(|e| {
                            std::io::Error::new(
                                ErrorKind::Other,
                                format!("commandq read: {e}"),
                            )
                        })?;
                }
                
                let dump = &cmd_bytes[..cmd_bytes.len().min(64)];
                trace!("cmd rx {} bytes: {:02x?}", cmd_bytes.len(), dump);

                // Dispatch through the virtio-media runner.
                let mut reader = Cursor::new(cmd_bytes);
                let mut response: Vec<u8> = Vec::new();
                {
                    let mut runner = self.runner.lock().unwrap();
                    runner.handle_command(&mut reader, &mut response);
                }
                
                let rdump = &response[..response.len().min(64)];
                trace!("cmd tx {} bytes: {:02x?}", response.len(), rdump);

                // Scatter the response into the device-writable part.
                let mut written = 0usize;
                for desc in chain.clone().writable() {
                    if written >= response.len() {
                        break;
                    }
                    let end =
                        std::cmp::min(response.len(), written + desc.len() as usize);
                    mem.write_slice(&response[written..end], desc.addr())
                        .map_err(|e| {
                            std::io::Error::new(
                                ErrorKind::Other,
                                format!("commandq write: {e}"),
                            )
                        })?;
                    written = end;
                }
                if written < response.len() {
                    warn!(
                        "response truncated: {written}/{} bytes (guest buffer too small)",
                        response.len()
                    );
                }

                let mut state = vring.get_mut();
                let queue = state.get_queue_mut();
                let mem_at = self.mem_view().unwrap();
                queue
                    .add_used(&*mem_at.memory(), head, written as u32)
                    .map_err(|e| {
                        std::io::Error::new(ErrorKind::Other, format!("add_used: {e}"))
                    })?;
            }

            vring
                .signal_used_queue()
                .map_err(|e| std::io::Error::new(ErrorKind::Other, format!("signal: {e}")))?;
        }
    }

    fn mem_view(&self) -> Option<Gm> {
        self.mem.get()
    }
}

// NOTE: the *immutable* backend trait is implemented on purpose. Session
// registration (`DaemonPoller::add_session`) is invoked from within
// `handle_event`, and `VringEpollHandler::register_listener` calls back into
// `backend.num_queues()`. With the `Arc<RwLock<_>>` + `VhostUserBackendMut`
// arrangement that read-locks an RwLock whose write half is already held by
// the same thread -> deadlock. All MediaBackend state is interior-mutable
// anyway, so `&self` costs nothing.
impl VhostUserBackend for MediaBackend {
    type Bitmap = ();
    type Vring = VringRwLock<Gm>;

    fn num_queues(&self) -> usize {
        NUM_QUEUES
    }

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE
    }

    fn features(&self) -> u64 {
        (1 << VIRTIO_F_VERSION_1) | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::CONFIG
            | VhostUserProtocolFeatures::BACKEND_REQ
            | VhostUserProtocolFeatures::REPLY_ACK
            | VhostUserProtocolFeatures::SHMEM
    }

    fn get_config(&self, offset: u32, size: u32) -> Vec<u8> {
        let bytes: &[u8] = self.config.as_ref();
        let start = offset as usize;
        let end = std::cmp::min(bytes.len(), start.saturating_add(size as usize));
        if start >= bytes.len() {
            return Vec::new();
        }
        bytes[start..end].to_vec()
    }

    fn get_shmem_config(&self) -> std::io::Result<VhostUserShMemConfig> {
        Ok(VhostUserShMemConfig::new(1, &[self.shm_size]))
    }

    fn set_event_idx(&self, _enabled: bool) {
        // VIRTIO_RING_F_EVENT_IDX is not offered in features(), so this is
        // never called with `true`.
    }
    
    fn exit_event(&self, _thread_index: usize) -> Option<(EventConsumer, EventNotifier)> {
        // Without this, VhostUserHandler::drop has no way to wake the vring
        // worker out of epoll_wait, and joining it hangs forever (observed:
        // main thread parked in pthread_join on every clean disconnect).
        let (reader, writer) = std::io::pipe().ok()?;
        // SAFETY: both fds are freshly created and ownership is transferred.
        Some(unsafe {
            (
                EventConsumer::from_raw_fd(reader.into_raw_fd()),
                EventNotifier::from_raw_fd(writer.into_raw_fd()),
            )
        })
    }

    fn set_backend_req_fd(&self, backend: Backend) {
        info!("backend request channel established");
        self.backend_handle.set(backend);
    }

    fn update_memory(&self, mem: Gm) -> std::io::Result<()> {
        debug!("guest memory table updated");
        self.mem.set(mem);
        Ok(())
    }

    fn handle_event(
        &self,
        device_event: u16,
        evset: EventSet,
        vrings: &[Self::Vring],
        _thread_id: usize,
    ) -> std::io::Result<()> {
        if evset != EventSet::IN {
            return Err(std::io::Error::new(
                ErrorKind::Other,
                "unexpected event set",
            ));
        }

        // Bind the event queue proxy as soon as we see any activity.
        if let (Some(eventq), Some(mem)) = (vrings.get(EVENT_Q as usize), self.mem_view()) {
            self.event_queue.bind(eventq.clone(), mem);
        }

        match device_event {
            COMMAND_Q => self.process_command_queue(&vrings[COMMAND_Q as usize]),
            EVENT_Q => {
                // Guest replenished event descriptors; nothing to do actively.
                Ok(())
            }
            ev if ev >= SESSION_EVENT_BASE => {
                // A session's poll_fd (eventfd) became readable: the backend
                // has frames/events pending. Drive the device's processing.
                let session_id = (ev - SESSION_EVENT_BASE) as u32;
                let mut runner = self.runner.lock().unwrap();
                let runner = &mut *runner;
                if let Some(session) = runner.sessions.get_mut(&session_id) {
                    if let Err(e) =
                        <MediaDevice as VirtioMediaDevice<CmdReader, CmdWriter>>::process_events(
                            &mut runner.device,
                            session,
                        )
                    {
                        error!("process_events(session {session_id}): errno {e}");
                    }
                } else {
                    warn!("session event for unknown session {session_id}");
                }
                Ok(())
            }
            other => {
                error!("unexpected queue event {other}");
                Err(std::io::Error::new(ErrorKind::Other, "bad queue index"))
            }
        }
    }
}
