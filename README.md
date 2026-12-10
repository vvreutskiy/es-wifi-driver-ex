# es-wifi-driver-ex

[![CI](https://github.com/vvreutskiy/es-wifi-driver-ex/actions/workflows/ci.yml/badge.svg)](https://github.com/vvreutskiy/es-wifi-driver-ex/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/es-wifi-driver-ex.svg)](https://crates.io/crates/es-wifi-driver-ex)
[![docs.rs](https://docs.rs/es-wifi-driver-ex/badge.svg)](https://docs.rs/es-wifi-driver-ex)

Async driver for the Inventek ES-WiFi module (ISM43362) over SPI. It implements the
`embedded-nal-async` and `embedded-io-async` traits. `no_std`, no allocator.

The module is on the ST B-L475E-IOT01A and B-L4S5I-IOT01A boards. We tested only the
B-L475E-IOT01A. This crate is a fork of
[drogue-iot/es-wifi-driver](https://github.com/drogue-iot/es-wifi-driver) (crate
`es-wifi-driver`), with a changed API.

## Features

- TCP client (`TcpConnect`) and TCP server (`EsWifi::listen`), with the
  `embedded-io-async` `Read` and `Write` traits
- UDP with connected and bound sockets (`UdpStack`), datagrams of 1 to 1460 bytes
- DNS lookup (`Dns`, command `D0`)
- TLS client (`EsWifi::tls_connect`), with the CA and client files in the module
- MQTT client over plain TCP (`EsWifi::mqtt_connect`, command `PM`), up to 3 topics
- Join with all security types of the module (`C3=0..5`), DHCP or a static IP
- Link check, `rejoin`, join retries and auto connect
- Access point mode (`EsWifi::run_ap`), WPA2 only
- Scan, ping, RSSI, MAC address, network settings and UTC time
- Write timeout for each socket (command `PY`)
- Logs with `defmt` or `log`

> ⚠️ **Do not use TLS or MQTT if you can use another method.** The module can hang on a TLS
> connect and after an MQTT broker failure, and only a module reset recovers it. A reset ends
> all sockets. Read [Known limits](#known-limits) first.

## Status

We tested all items in this table on a B-L475E-IOT01A board (module firmware C3.5.2.7).
The access points were a home access point and hostapd on an Orange Pi 5.

| Feature | Result on the board |
|---|---|
| Join with `Wpa2` and `WpaWpa2` on a WPA2 AES network, and with `Open` on an open network | joins; on the WPA2 AES network, `Open`, `Wep`, `Wpa` and `Wpa2Tkip` give `Join(UnableToAssociate)` |
| TCP client: connect, write, read, end of stream | echo works; `read` gives `Ok(0)` after a FIN, and after an RST once a write failed (3 of 3) |
| TCP server (`listen`, `accept`) | one client at a time; checked with 3 clients in the queue |
| UDP connected socket | echo with a python3 asyncio echo server |
| DNS lookup (`D0`) with a static IP | 0 of 60 lookups failed with a second DNS server; 4 of 90 failed without one |
| TLS client (`tls_connect`) | TLS 1.2 to an ECDSA P-256 server; after `tls_connect_insecure`, the next `tls_connect` checks the server again |
| MQTT client over TCP (publish, receive) | works with a Mosquitto broker; the recovery after a broker failure is not reliable |
| Scan (`F0`, `F3`) and ping (`T0` to `T3`) | a scan takes about 2 s, also before the join; with about 25 access points in range use `scan_channel` or `scan_all_channels` (channels 1 to 11); a ping with no answer gives `Timeout` after about 1 s |
| Static IP | 192.168.100.250 joined, did a TCP echo and answered pings |
| Link loss (hostapd stopped, link check set to 10 s) | the link check saw the loss in 1 to 10 s; the driver joined again about 10 s later |
| Write timeout (`PY`) | a stalled write gives `Timeout` about 0.2 s after the timeout |
| UTC time (`GT`) | the time is there right after the join |
| Access point mode (one station, WPA2, channel 6) | start, 10 TCP echoes, a second client in the queue, `disconnect`, `rejoin`, change to station mode |

## Usage

```rust,ignore
use embedded_io_async::{Read, Write};
use embedded_nal_async::TcpConnect;
use es_wifi_driver_ex::{EsWifi, IpConfig, Pins, Security};
use static_cell::StaticCell;

// spi: embedded-hal-async SpiBus (the examples use 4 MHz)
// cs, reset, wake: OutputPin (start CS high, RESET and WAKEUP low)
// ready: InputPin + Wait (pull-up)
type Wifi = EsWifi<Pins<Spi, Cs, Reset, Wake, Ready>>;
static WIFI: StaticCell<Wifi> = StaticCell::new();
let wifi: &'static Wifi = WIFI.init(EsWifi::new(Pins::new(spi, cs, reset, wake, ready)));

// Task 1: reset the module, join, and serve the sockets. Do not drop this future.
if let Err(e) = wifi.run("my-ssid", "my-password", Security::WpaWpa2, IpConfig::Dhcp).await {
    // The first join or the bus failed. Wait, then call run again.
}

// Task 2: connect waits for the join.
let mut socket = wifi.connect(addr).await?;
socket.write_all(b"ping").await?;
let n = socket.read(&mut buf).await?; // Ok(0): the peer closed the connection.
```

Run `EsWifi::run` in its own task. It resets the module, joins the network and closes
dropped sockets. Every 30 s it checks the link. When the link is down, it resets the
module and joins again. A module reset ends all sockets: drop a socket after an error,
and connect again.

`EsWifi::run_ap` makes the module a WPA2 access point at 192.168.10.1.

Cargo features: `std` (default) is for the host tests. On the MCU, set
`default-features = false` and add `defmt` or `log` for the logs. Use only one of them.

## B-L475E-IOT01A wiring

| Signal | Pin |
|---|---|
| SPI3 SCK / MISO / MOSI | PC10 / PC11 / PC12 |
| CS | PE0 (active low) |
| READY | PE1 (EXTI1, pull-up) |
| RESET | PE8 (active low) |
| WAKEUP | PB13 |
| BOOT | PB12 (keep it low) |

## Examples

The examples are in `examples/`. Build them from the example directory, and run them with
[probe-rs](https://probe.rs). First copy `.env.example` to `.env`, and set `WIFI_SSID` and
`WIFI_PSK`. `build.rs` gives the values in `.env` to the compiler. Do not commit `.env`.

| Example | What it does |
|---|---|
| `stm32l4-discovery-kit` | TCP client. It logs a scan of channels 1 to 11, the MAC address, the network settings, a DNS lookup, a ping and the UTC time. Then it sends `MESSAGE` to `TARGET_HOST:TARGET_PORT`, checks the echo, and does this again each second. `UDP_PORT` adds a UDP echo check. `TLS_HOST` and `TLS_PORT` add a TLS echo check. `MQTT_HOST` adds an MQTT check. |
| `stm32l4-discovery-kit-server` | TCP echo server on `LISTEN_PORT`. With `AP_SSID`, the board is a WPA2 access point at 192.168.10.1. |

```sh
cd examples/stm32l4-discovery-kit
cp .env.example .env
cargo run --release
```

If more than one probe is connected, select one with its `VID:PID` (see `probe-rs list`):

```sh
cargo run --release -- --probe <VID>:<PID>
```

The README of each example tells which servers to start, and how to make the TLS files.

## Tests

```sh
cargo test
```

The host tests use a mock module behind the `Bus` trait. They need the default `std`
feature.

## Known limits

- IPv4 only. A TCP server has one client at a time. At most 3 servers (TCP listeners and
  bound UDP sockets together).
- TLS 1.2 only, with an ECDSA P-256 server key. No SNI and no host name check. The server
  handshake must stay under about 1 KB.
- MQTT uses plain TCP only. The recovery after a broker failure is not reliable. Do not
  call `utc_time` before `mqtt_connect`.
- Do not put `with_timeout` around a socket write or a UDP receive. A dropped write future
  corrupts the next command. For UDP, use `receive_timeout`.
- A module reset ends all sockets. The driver resets the module after a bus timeout, after
  a lost link and after `rejoin`.

[LIMITS.md](LIMITS.md) has all the module limits that we checked on the board. `TODO.md`
has the open issues.

## How this code was made

The original driver is
[drogue-iot/es-wifi-driver](https://github.com/drogue-iot/es-wifi-driver).
AI (Anthropic Claude) generated the changes after the fork. We tested them on the
hardware listed above. The references were:

- The Inventek AT command manual of the ISM43362 module
- [drogue-iot/es-wifi-driver](https://github.com/drogue-iot/es-wifi-driver)
- [STM32CubeL4](https://github.com/STMicroelectronics/STM32CubeL4) V1.18.2, the
  B-L475E-IOT01A Wi-Fi applications (`es_wifi.c`, `es_wifi_io.c`)
- [Zephyr eswifi driver](https://github.com/zephyrproject-rtos/zephyr/tree/main/drivers/wifi/eswifi)
  (`eswifi_core.c`, `eswifi_bus_spi.c`)

## License

Apache-2.0. See the `LICENSE` file.
