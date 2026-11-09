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

## Settings for a router

```sh
udp2nlane client -listen 127.0.0.1:3400 -connect-udp SERVER:8301 -lanes 2 -threads 1 -hedge 0 \
    -metrics 127.0.0.1:9100 -key-file /etc/udp2nlane/router.key -server-key SERVER_PUBLIC
```

- **UDP lanes** cost the least CPU there (no kernel TCP per lane). Measured on the MT7981B (0.0.58): 1.7-1.9x the CPU of plain
  WireGuard per Mbit; 8 streams carry 177-220 Mbit where plain WireGuard reaches 321-371 (the two cores are the limit), a
  single stream matches plain. User space is at its limit on this SoC; an
  in-kernel (eBPF) data path is a planned item, not built.
- **2 lanes** cost the same per Mbit as 4 on that router; use `-lanes 2` on two-core devices (the default is 4).
- **`-hedge 0`** on two-core devices: hedging sends every fast-path datagram (up to `-fast` bytes, 150 by default) on two lanes, which costs CPU the router does not have. Nothing sets these automatically; on a host with spare cores keep the defaults.
- Keep the lane cap on (the default).
- `-threads 1`; core placement and threaded NAPI were tried and did not help (driver unsupported).

On a metered mobile line, the UDP lane adds about 1.5 % per datagram of header and retransmissions on top of the payload;
budget data use accordingly.
