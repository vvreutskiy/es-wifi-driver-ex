# TODO

## Features

Missing compared with the ST `es_wifi.c` driver and the IWIN command reference. Ranked by value.
Not checked: reply formats, and which commands firmware C3.5.2.5 accepts.

1. Link status and disconnect: `CS`, `CD`. Detect link loss, leave the network before a re-join.
2. DNS lookup: `D0=host`. Today `P3` needs a raw IP.
3. UDP: send-to and receive-from (`P1`, `S3`, `R0`, then `P?` for the sender). Check the `P1` values in the manual first.
4. TLS client: `PF`, `PG` for credentials, `P9` for the verification level.
5. Network info and MAC: `C?`, `Z5`, `I?`.
6. Static IP and DNS: `C4`, `C6`–`C9`.
7. Scan and all security types: `F0`, `C3=0..4`. Today only `C3=4` is sent.
8. Send timeout: `S2=ms` before `S3`.

Lower value:
- Ping: `T0`–`T3`.
- Access point mode: `A0`–`A2`.
- Multi-client server: `P7`.
- MQTT: `PM`.
- Auto-connect and join retry: `CC`, `CB`.
- UTC time: `GT`.
- Over-the-air update.

## Issues

### Reconnect

The client example fails after about 1 minute of reconnects.

**Status:** open. Found on 2026-12-05. Not caused by the `write_words` change.

#### Symptom
The client example `examples/stm32l4-discovery-kit` connects, writes, reads, and drops the socket in a loop.
After 37 to 60 cycles (about 50 to 60 s) it panics with one of these errors:

| Commit | Error | Panic line |
|---|---|---|
| `8092acf` | `WriteError` after about 37 cycles (49 s) | `main.rs:75` (`write`) |
| `cd647d1` | `ConnectError` after about 60 s | `main.rs:74` (`connect`) |

#### What works
One open connection with 420 write/read cycles over 110 s ran without errors.
So the SPI write path and long-running reads and writes are stable.
The fault is in the repeated connect and close sequence.

#### Test setup
- Board: B-L475E-IOT01A, WiFi `mgts219`.
- Echo server: `/tmp/srv/echo.py` (asyncio, port 8088) on `opi5` (192.168.100.102).
- Command: `cargo run --release` in `examples/stm32l4-discovery-kit` with a `.env` file.

#### Ideas to check first
1. Log the first AT command that fails in `connect` and `write`. Compare it with the `P?` socket status.
2. Check if the module runs out of sockets. `Drop` sends `Control::Close` and the module may close the socket late.
3. Check if `SocketPool` and the module slot state differ after many open and close cycles.
4. Check the `Control::Close` path with a pause (for example 2 s) between cycles. Find the cycle time where the failure goes away.
5. Check the module free memory. The ST code may show a limit on the socket close rate.

### Other issues
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The WiFi join often fails 2 or 3 times before it works. Each retry takes about 13 s.
- A read on a closed client returns `ReadError`, not `Ok(0)`.

## Improvements

- Convert the crate to a Cargo workspace. The driver and both examples become members.
- Split `src/lib.rs` (1159 lines) into modules: `error`, `transport`, `wifi`, `tcp`, `server`, `socket`.
- Add one helper for simple AT commands (build, send, receive, return the reply body).
- Reduce the 5 generic parameters (`SPI`, `CS`, `RESET`, `WAKEUP`, `READY`) with one `Bus` type.
- Put TLS, UDP, scan, and ping behind Cargo features to save flash.
- Check if `embedded-nal-async` 0.9 has `Dns` and UDP traits to implement.
