# TODO

## Client example fails after about 1 minute of reconnects

**Status:** open. Found on 2026-12-05. Not caused by the `write_words` change.

### Symptom
The client example `examples/stm32l4-discovery-kit` connects, writes, reads, and drops the socket in a loop.
After 37 to 60 cycles (about 50 to 60 s) it panics with one of these errors:

| Commit | Error | Panic line |
|---|---|---|
| `8092acf` | `WriteError` after about 37 cycles (49 s) | `main.rs:75` (`write`) |
| `cd647d1` | `ConnectError` after about 60 s | `main.rs:74` (`connect`) |

### What works
One open connection with 420 write/read cycles over 110 s ran without errors.
So the SPI write path and long-running reads and writes are stable.
The fault is in the repeated connect and close sequence.

### Test setup
- Board: B-L475E-IOT01A, WiFi `mgts219`.
- Echo server: `/tmp/srv/echo.py` (asyncio, port 8088) on `opi5` (192.168.100.102).
- Command: `cargo run --release` in `examples/stm32l4-discovery-kit` with a `.env` file.

### Ideas to check first
1. Log the first AT command that fails in `connect` and `write`. Compare it with the `P?` socket status.
2. Check if the module runs out of sockets. `Drop` sends `Control::Close` and the module may close the socket late.
3. Check if `SocketPool` and the module slot state differ after many open and close cycles.
4. Check the `Control::Close` path with a pause (for example 2 s) between cycles. Find the cycle time where the failure goes away.
5. Check the module free memory. The ST code may show a limit on the socket close rate.

### Related, not fixed
- A panic ends in a HardFault in `__aeabi_memclr8` after the panic message. Not investigated.
- The WiFi join often fails 2 or 3 times before it works. Each retry takes about 13 s.
- A read on a closed client returns `ReadError`, not `Ok(0)`.
