// Copyright 2026 The vhost-device-media Authors.
// SPDX-License-Identifier: Apache-2.0 OR BSD-3-Clause

//! `SessionPoller` implementation wiring session poll FDs (eventfds signaled
//! by the capture backend on frame completion) into the daemon's epoll loop.
//!
//! `VringEpollHandler` reserves event data values `0..=num_queues` for the
//! vrings and the exit event; session `N` registers with data
//! `SESSION_EVENT_BASE + N`, which arrives in
//! `VhostUserBackendMut::handle_event` as `device_event`.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex};

use vhost_user_backend::VringEpollHandler;
use virtio_media::poll::SessionPoller;
use vmm_sys_util::epoll::EventSet;

use crate::backend::MediaBackend;

/// 0, 1 = vrings; 2 = exit event. Session N registers as BASE + N.
pub const SESSION_EVENT_BASE: u16 = 3;

type Handler = Arc<VringEpollHandler<Arc<MediaBackend>>>;

/// Late-bound handle to the daemon's epoll handler. The handler only exists
/// once `VhostUserDaemon` is created, which happens after the backend (and
/// thus this poller) is constructed, so `main` fills it in via
/// [`DaemonPoller::set_handler`] before serving.
#[derive(Clone, Default)]
pub struct DaemonPoller(Arc<Mutex<Option<Handler>>>);

impl DaemonPoller {
    pub fn set_handler(&self, handler: Handler) {
        *self.0.lock().unwrap() = Some(handler);
    }
    /// Drop the handler reference. Breaks the MediaBackend -> DaemonPoller ->
    /// VringEpollHandler -> Arc<MediaBackend> reference cycle so the backend
    /// (and its acquired camera) can actually be dropped between connections.
    pub fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

impl SessionPoller for DaemonPoller {
    fn add_session(&self, session: BorrowedFd, session_id: u32) -> Result<(), i32> {
        let guard = self.0.lock().unwrap();
        let Some(handler) = guard.as_ref() else {
            log::error!("session registered before epoll handler was set");
            return Err(libc::ENODEV);
        };
        handler
            .register_listener(
                session.as_raw_fd(),
                EventSet::IN,
                SESSION_EVENT_BASE as u64 + session_id as u64,
            )
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
    }

    fn remove_session(&self, session: BorrowedFd) {
        let guard = self.0.lock().unwrap();
        if let Some(handler) = guard.as_ref() {
            // epoll DEL keys on the fd; the data value only needs to pass the
            // handler's reserved-range check, hence MAX.
            let _ = handler.unregister_listener(session.as_raw_fd(), EventSet::IN, u64::MAX);
        }
    }
}
