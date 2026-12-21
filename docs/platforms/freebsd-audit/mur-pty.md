# FreeBSD platform audit: `mur-pty`

Part of the [FreeBSD platform compatibility audit](../freebsd-audit.md). Every row here is for a file under `mur-pty/`.

| file | matched source | binary reachability | classification | required change | task |
|---|---|---|---|---|---|
| `mur-pty/src/broker.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | `DevPtmx` allocator type (`posix_openpt` + `TIOCGPTPEER`); Linux-only, the macOS/FreeBSD agent never uses a broker. Linux CI compiles this branch. | Task 6 |
| `mur-pty/src/broker.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | `Allocator` impl for `DevPtmx`; Linux-only, Linux CI compiles this branch. | Task 6 |
| `mur-pty/src/fdpass.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Linux send flags add `MSG_NOSIGNAL`; non-Linux (incl. FreeBSD) relies on `SO_NOSIGPIPE` set in `socket::prepare`. | Task 6 |
| `mur-pty/src/fdpass.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Non-Linux send flags (`MSG_DONTWAIT` only); FreeBSD takes this branch and gets SIGPIPE suppression from `SO_NOSIGPIPE`. | Task 6 |
| `mur-pty/src/fdpass.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Linux receives with `MSG_CMSG_CLOEXEC` so passed fds are close-on-exec atomically. | Task 6 |
| `mur-pty/src/fdpass.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Non-Linux receive flags are 0; FreeBSD takes this branch and fds are marked close-on-exec right after `recvmsg`. | Task 6 |
| `mur-pty/src/fdpass.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Sets `FD_CLOEXEC` on received fds where `MSG_CMSG_CLOEXEC` is not used; FreeBSD takes this branch. | Task 6 |
| `mur-pty/src/lib.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Re-exports the Linux `/dev/ptmx` allocator; the broker is Linux-only per the spec, FreeBSD has no broker. | Task 6 |
| `mur-pty/src/pty.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Allocates from `/dev/ptmx` with `TIOCGPTPEER`, falling back to `ptsname_r`; Linux CI compiles this branch. | Task 6 |
| `mur-pty/src/pty.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | `ptsname_r` helper for the `TIOCGPTPEER` fallback; Linux-only. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Broker socket is `SOCK_SEQPACKET` on Linux, as the spec requires. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Non-Linux uses message-oriented `SOCK_DGRAM` (macOS lacks `AF_UNIX` seqpacket); FreeBSD takes this branch, used by tests only. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Linux sets `SOCK_CLOEXEC` atomically in `socketpair`. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Non-Linux creates the pair without type flags; FreeBSD takes this branch and `prepare` sets close-on-exec afterwards. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(not(target_os = "linux"))]` | not reachable yet (crate not wired into a release binary) | `portable` | Sets `FD_CLOEXEC` and `SO_NOSIGPIPE` per fd; FreeBSD takes this branch. | Task 6 |
| `mur-pty/src/socket.rs` | `#[cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Linux needs no per-fd setup; silences the unused binding only. | Task 6 |
| `mur-pty/tests/linux_ptmx.rs` | `#![cfg(target_os = "linux")]` | not reachable yet (crate not wired into a release binary) | `portable` | Integration test for the real `/dev/ptmx` allocator; runs on Linux CI only. | Task 6 |
