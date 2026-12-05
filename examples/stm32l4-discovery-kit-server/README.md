# STM32 IOT01A server example

This example runs on the STM32 IOT01A development kits (B-L475E-IOT01A).

It joins a Wi-Fi network and starts a TCP echo server. The module serves one client at a time. The server logs the address of each client and sends back what it receives.

## Prerequisites

* [rustup](https://rustup.rs/). The toolchain and the target come from `rust-toolchain.toml`.
* [probe-rs](https://probe.rs/) to flash the board: `cargo install probe-rs-tools`.

## Configuring

Copy `.env.example` to `.env` and edit the values: the Wi-Fi name and password, and the port to listen on. Cargo does not read `.env` itself; `build.rs` passes the values to the compiler.

## Running

```
cargo run --release
```

Wait for the log line `Listening on port 8080`. The log does not show the board address, so look for it in your router. Then connect from your computer:

```
ncat <board-ip> 8080
```
