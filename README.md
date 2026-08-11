# vhost-device-media

vhost-user daemon for **virtio-media** (VIRTIO device ID 48), exposing a host
camera to a guest through libcamera. Running the device as a standalone
vhost-user backend decouples it from any particular VMM: the same device
implementation that runs in-process in crosvm is served here to any
vhost-user front-end, with MMAP buffers delivered to the guest via
`VHOST_USER_BACKEND_SHMEM_MAP` (`VHOST_USER_PROTOCOL_F_SHMEM`, in QEMU
master since the 10.2 release).

Validated end-to-end against an Ubuntu 24.04 guest on QEMU master: full
`v4l2-compliance` pass (55/55 including streaming), MMAP and USERPTR capture,
and live frames from a physical laptop camera through libcamera.

## Architecture

```
guest v4l2 application
  └─ virtio-media.ko (out-of-tree guest driver)
       └─ virtio PCI transport (QEMU vhost-user-test-device-pci, virtio-id=48)
            ├─ commandq/eventq vrings ──► vhost-user-backend event loop
            │                              └─ VirtioMediaDeviceRunner
            │                                   └─ CaptureDevice<LibcameraBackend>
            │                                        └─ libcamera ─► host camera
            └─ VIRTIO shared memory region (BAR)
                 ◄── SHMEM_MAP/UNMAP backend requests (MMAP buffers)
```

Module map:

- `backend.rs` — `VhostUserBackend` impl. commandq descriptor chains are
  gathered into owned buffers, dispatched through
  `VirtioMediaDeviceRunner::handle_command`, and the response scattered back
  into the device-writable descriptors. Protocol features:
  `CONFIG | BACKEND_REQ | REPLY_ACK | SHMEM`. The *immutable* backend trait
  is implemented deliberately: session registration re-enters
  `backend.num_queues()` from inside `handle_event`, which deadlocks under
  the `Arc<RwLock<_>> + VhostUserBackendMut` arrangement.
- `shmem.rs` — `VirtioMediaHostMemoryMapper` over SHMEM_MAP/UNMAP. Runs its
  own non-overlapping first-fit page allocator because `MmapMappingManager`
  deliberately overlaps buffer offset ranges (V4L2 32-bit offset trick) while
  the QEMU front-end rejects overlapping maps. Map and unmap both use the
  page-aligned length so the front-end's exact-match unmap lookup succeeds.
- `event_queue.rs` — `VirtioMediaEventQueue` proxy popping pre-posted eventq
  descriptors for DQBUF/error events.
- `guest_mem.rs` — `VirtioMediaGuestMemoryMapper` giving linear host views of
  sparse guest SG lists (copy-in / write-back-on-drop). This is the USERPTR
  data path.
- `poller.rs` — `SessionPoller` registering session eventfds (signaled by the
  capture backend on frame completion) into the daemon's
  `VringEpollHandler`, arriving in `handle_event` as custom events at
  `SESSION_EVENT_BASE + session_id`.

## Building

Requires a `virtio-media` checkout with USERPTR capture-device support and
the memfd page-rounding fix as a sibling directory — both the device
library and the libcamera backend are path dependencies:

```
virtio_media_playground/
├── virtio-media/
└── vhost-device-media/    # this crate
```

Host prerequisites (Ubuntu):

```sh
sudo apt install libclang-dev linux-libc-dev libcamera-dev
cargo build --release
```

Rust ≥ 1.85 (the dependency tree contains edition-2024 crates). The user
running the daemon must have access to the camera device nodes (typically
membership in the `video` group).

## QEMU (front-end)

Needs QEMU with `VHOST_USER_PROTOCOL_F_SHMEM` — master after the 10.2
release. Additionally, `virtio_id_to_name()` asserts on device IDs beyond
its name table, which does not yet include 48; apply this local patch:

- `include/standard-headers/linux/virtio_ids.h`:
  `#define VIRTIO_ID_MEDIA 48 /* virtio media */`
- `hw/virtio/virtio.c`, end of `virtio_device_names[]`:
  `[VIRTIO_ID_MEDIA] = "virtio-media"`

Build:

```sh
sudo apt install ninja-build meson libglib2.0-dev libpixman-1-dev libslirp-dev
./configure --target-list=x86_64-softmmu --enable-slirp
make -C build -j$(nproc)
```

The generic front-end is `vhost-user-test-device-pci` (renamed from
`vhost-user-device-pci` upstream and made user-creatable; the SHMEM series
adds the shared memory BAR to it).

## Running

Daemon:

```sh
RUST_LOG=debug ./target/release/vhost-device-media \
  --socket-path /tmp/media.sock \
  --camera-index 0        # as ordered by `cam -l`, zero-based
```

`--shm-size-mib` (default 256) sizes the VIRTIO shared memory region backing
MMAP buffers. `RUST_LOG=trace` additionally hex-dumps every command/response
on the commandq.

QEMU (guest RAM **must** be shared memfd/file-backed for vhost-user;
`config_size=40` = `sizeof(struct virtio_media_config)`):

```sh
qemu-system-x86_64 \
  -enable-kvm -cpu host -smp 4 -m 4G \
  -object memory-backend-memfd,id=mem,size=4G,share=on \
  -numa node,memdev=mem \
  -drive file=ubuntu.img,format=qcow2,if=virtio \
  -chardev socket,id=media,path=/tmp/media.sock \
  -device vhost-user-test-device-pci,chardev=media,virtio-id=48,num_vqs=2,config_size=40 \
  -netdev user,id=net0,hostfwd=tcp::2222-:22 -device virtio-net-pci,netdev=net0 \
  -nographic
```

The daemon accepts one front-end connection at a time and re-listens with
fresh device state after disconnect, so guest reboots and QEMU restarts do
not require a daemon restart.

## Guest setup

Ubuntu 24.04 with the HWE kernel (the driver targets recent mainline; the
6.8 GA kernel is too old — `sudo apt install linux-generic-hwe-24.04`).
Build and load the driver:

```sh
sudo apt install build-essential "linux-headers-$(uname -r)" v4l-utils
cd virtio-media/driver && make
sudo make -C /lib/modules/$(uname -r)/build M=$PWD modules_install
sudo depmod -a
sudo modprobe virtio-media allow_userptr=1
```

## Validation

Tested with `SimpleCaptureDevice`, `CaptureDevice<TestCaptureBackend>`, and
`CaptureDevice<LibcameraBackend>` with a physical UVC camera:

- `v4l2-compliance`: 46/46; `v4l2-compliance -s` (streaming): 55/55,
  0 failures, including MMAP under no-poll/select/epoll and USERPTR under
  no-poll/select. DMABUF is not supported (matching the guest driver).
- `v4l2-ctl --stream-mmap`: byte-exact test-pattern captures; live MJPG/YUYV
  1280x720@30 frames from the physical camera, verified by extracting and
  viewing a captured JPEG on the host.
- Multiple sequential front-end connections against one daemon process.

## Known limitations

- Single front-end connection at a time (vhost-user single-client model).
- Command dispatch is buffered (gather/scatter memcpy per command), and
  USERPTR mappings are copy-in/write-back rather than zero-copy. Both are
  correctness-first choices; no measured need for zero-copy yet.
- Events are dropped with a warning if the guest's pre-posted eventq
  descriptor pool is exhausted (crosvm blocks instead).
- `TestCaptureBackend` is not currently buildable without libcamera; a
  camera-free test-device build is a stated follow-up.
- Path dependencies pin this crate to a sibling `virtio-media` checkout;
  to be replaced with versioned dependencies once the required device
  library changes are published.
