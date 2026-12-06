# STM32 IOT01A client example

This example runs on the STM32 IOT01A development kits (B-L475E-IOT01A).

It joins a Wi-Fi network, connects to a TCP server, sends a message and expects to receive the same data back (a typical echo server).

NOTE: There are multiple variants of this kit, so the example might need modifications.

## Prerequisites

* [rustup](https://rustup.rs/). The toolchain and the target come from `rust-toolchain.toml`.
* [probe-rs](https://probe.rs/) to flash the board: `cargo install probe-rs-tools`.
* An echo server that the board can reach, for example `ncat -l -k -p 8088 --exec /bin/cat`.
* For the optional UDP check (`UDP_PORT` in `.env`): a UDP echo server on `TARGET_HOST`, for example `socat UDP4-RECVFROM:8089,fork EXEC:cat` (the board was tested against a small python3 asyncio echo on a Orange Pi 5). The board also listens on UDP port 8091 and sends back each datagram that it gets: send one to the board.
* For the optional TLS check (`TLS_HOST` and `TLS_PORT` in `.env`): the socat line on `TLS_HOST` (a TLS echo server with an ECDSA P-256 certificate of the CA in `tls/ca.pem`; see "TLS limits" in the driver README):
  `socat OPENSSL-LISTEN:8461,reuseaddr,fork,cert=s1.pem,key=s1.key,verify=0,cipher=ALL:@SECLEVEL=0 EXEC:cat`.
  The files in `tls/` are dummy keys for this example only. The module needs a client certificate and key to verify the server (`P9=2`); the server does not have to check them. The module keeps them in its flash (certificate set 3): set `TLS_WRITE_CERTS=1` for one run to write `tls/*`, then remove it.

## Configuring

Copy `.env.example` to `.env` and edit the values: the Wi-Fi name and password, and the host, port and text to send. Cargo does not read `.env` itself; `build.rs` passes the values to the compiler. A variable that is set in the shell overrides `.env`.

## Running

```
cargo run --release
```

## Troubleshooting

If you have more than one probe, select one with its `VID:PID` (see `probe-rs list`):

```
cargo run --release -- --probe <VID>:<PID>
```
