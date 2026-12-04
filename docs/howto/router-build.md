# How to build for a small router (aarch64, static)

A static musl binary runs on OpenWrt-class routers without any library on the device. Measured target: an MT7981B
(two Cortex-A53 cores) running OpenWrt.

```sh
rustup target add aarch64-unknown-linux-musl
sudo apt install gcc-aarch64-linux-gnu          # the cross linker
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc \
CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc \
AR_aarch64_unknown_linux_musl=aarch64-linux-gnu-ar \
RUSTFLAGS="-C target-feature=+crt-static" \
cargo build --release --target aarch64-unknown-linux-musl
file target/aarch64-unknown-linux-musl/release/udp2nlane   # statically linked
```

Copy it to the router (`scp`, then `chmod +x`) and check `udp2nlane --version` there; the version must match the server's.

## aarch64 hosts with glibc (Raspberry Pi OS, Ubuntu): use the -gnu build

On a Raspberry Pi 4 under Ubuntu (kernel 7.0.0-1024-raspi) the musl build made every clock read a system call (about 48,600 per
second during a 143 Mbit upload, 92 % of its system calls; about 6,000 per second idle). That kernel's vDSO carries only a
GNU hash table, and musl's vDSO lookup needs the older DT_HASH table, so musl falls back to the syscall; glibc reads either. On
such hosts use the release asset `udp2nlane-aarch64-gnu` (dynamically linked against glibc, needs glibc 2.34 or newer), or
build it:

```sh
rustup target add aarch64-unknown-linux-gnu
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
cargo build --release --target aarch64-unknown-linux-gnu
```

To check a host: `readelf -d` on its vDSO (`[vdso]` in `/proc/self/maps`) shows `HASH` or only `GNU_HASH`. OpenWrt 6.12 on the
MT7981B has both, so the static musl build gets the vDSO there and stays the router build.

## Settings for a router

```sh
udp2nlane client -listen 127.0.0.1:3400 -connect-udp SERVER:8301 -lanes 2 -threads 1 -hedge 0 \
    -metrics 127.0.0.1:9100 -key-file /etc/udp2nlane/router.key -server-key SERVER_PUBLIC
```

- **UDP lanes** cost the least CPU there (no kernel TCP per lane). Measured on the MT7981B (0.0.58): a single stream matches plain
  WireGuard; many streams top out near 200 Mbit (177-220) where plain WireGuard reaches 321-371, about 1.5x what TCP lanes
  reach there. The two cores are the limit: each packet is received twice by the kernel (lane datagram, then the WireGuard
  datagram looped back) with a user-space hop between, 1.7-1.9x plain WireGuard's CPU per Mbit. This ceiling is accepted for
  0.1; an in-kernel data path is the exploration after it. See [limits](../handbook/limits.md).
- **2 lanes** cost the same per Mbit as 4 on that router; use `-lanes 2` on two-core devices (the default is 4).
- **`-hedge 0`** on two-core devices: hedging sends every fast-path datagram (up to `-fast` bytes, 150 by default) on two lanes, which costs CPU the router does not have. Nothing sets these automatically; on a host with spare cores keep the defaults.
- Keep the lane cap on (the default).
- `-threads 1`; core placement and threaded NAPI were tried and did not help (driver unsupported).

On a metered mobile line, the UDP lane adds about 1.5 % per datagram of header and retransmissions on top of the payload;
budget data use accordingly.
