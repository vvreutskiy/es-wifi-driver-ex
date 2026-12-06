# es-wifi-driver

[![CI](https://github.com/drogue-iot/es-wifi-driver/actions/workflows/ci.yaml/badge.svg)](https://github.com/drogue-iot/es-wifi-driver/actions/workflows/ci.yaml)
[![crates.io](https://img.shields.io/crates/v/es-wifi-driver.svg)](https://crates.io/crates/es-wifi-driver)
[![docs.rs](https://docs.rs/es-wifi-driver/badge.svg)](https://docs.rs/es-wifi-driver)
[![Matrix](https://img.shields.io/matrix/drogue-iot:matrix.org)](https://matrix.to/#/#drogue-iot:matrix.org)

Driver for the es-wifi adapter from Inventek. The adapter is used on boards such as [B-L475E-IOT01A](https://www.st.com/en/evaluation-tools/b-l475e-iot01a.html) and [B-L4S5I-IOT01A](https://www.st.com/en/evaluation-tools/b-l4s5i-iot01a.html).

## Features

* Implements `embedded-nal-async` traits
* Implements `embedded-io-async` traits
* TCP server: `EsWifi::listen` and `EsWifiListener::accept`, one client at a time
* DNS lookup, IPv4 only: `embedded_nal_async::Dns` (command `D0`)
* UDP, IPv4 only: `embedded_nal_async::UdpStack`, with connected and bound sockets and datagrams of 1 to 1460 bytes. Use `UdpStack::connect(&network, ..)`: `network.connect(..)` is TCP
* Link status, signal strength and disconnect: `EsWifi::link_up`, `EsWifi::rssi`, `EsWifi::disconnect` and `EsWifi::rejoin`
* Logging with `defmt` or `log` (feature `defmt` or `log`; use one of them)
* Full async support, based on `embassy` libraries

## Examples

For the B-L475E-IOT01A board:

* [examples/stm32l4-discovery-kit](examples/stm32l4-discovery-kit): a TCP client that sends a message and expects an echo. With `UDP_PORT` it also does a UDP echo check.
* [examples/stm32l4-discovery-kit-server](examples/stm32l4-discovery-kit-server): a TCP echo server.
