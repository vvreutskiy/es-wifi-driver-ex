# STM32 IOT01A client example

This example runs on the STM32 IOT01A development kits (B-L475E-IOT01A).

It joins a Wi-Fi network, connects to a TCP server, sends a message and expects to receive the same data back (a typical echo server).

NOTE: There are multiple variants of this kit, so the example might need modifications.

## Prerequisites

* [rustup](https://rustup.rs/). The toolchain and the target come from `rust-toolchain.toml`.
* [probe-rs](https://probe.rs/) to flash the board: `cargo install probe-rs-tools`.
* An echo server that the board can reach, for example `ncat -l -k -p 8088 --exec /bin/cat`.
* For the optional UDP check (`UDP_PORT` in `.env`): a UDP echo server on `TARGET_HOST`, for example `socat UDP4-RECVFROM:8089,fork EXEC:cat` (the board was tested against a small python3 asyncio echo on a Orange Pi 5). The board also listens on UDP port 8091 and sends back each datagram that it gets: send one to the board.
* For the optional MQTT check (`MQTT_HOST`, `MQTT_PORT`, `MQTT_USER` and `MQTT_PASSWORD` in `.env`, all commented out in `.env.example`): an MQTT broker on `MQTT_HOST`, for example Mosquitto, **started before the board runs** (a stopped broker hangs the module for 10 s, and the driver then resets it). The board subscribes to `es/in` and publishes to `es/out` and `es/other`. Publish a message to `es/in` while the example polls (20 s) to see it in the log. The example never logs the user name or the password. `cargo build -vv` prints the values of `.env`, and the firmware image holds them. Do not share that output or the image.
* For the optional TLS check (`TLS_HOST` and `TLS_PORT` in `.env`, both commented out in `.env.example`): a TLS echo server on `TLS_HOST`, **started before the board runs** (a closed port hangs the module for 10 s, and the driver then resets it). The server needs an ECDSA P-256 leaf certificate (a single one, no chain: the module hangs when the server handshake is about 1 KB or more) that is signed by the CA in `tls/ca.pem`; see "TLS limits" in the driver README. This python3 script is an echo server (checked from the same host with `openssl s_client -connect 127.0.0.1:8461 -CAfile ca.pem`; run it as `python3 tls_echo.py server.pem server.key 8461`):
  ```python
  import socketserver, ssl, sys

  ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
  ctx.maximum_version = ssl.TLSVersion.TLSv1_2
  ctx.set_ciphers("ALL:@SECLEVEL=0")
  ctx.load_cert_chain(sys.argv[1], sys.argv[2])


  class Echo(socketserver.BaseRequestHandler):
      def handle(self):
          with ctx.wrap_socket(self.request, server_side=True) as s:
              while data := s.recv(1024):
                  s.sendall(data)


  socketserver.ThreadingTCPServer.allow_reuse_address = True
  socketserver.ThreadingTCPServer(("", int(sys.argv[3])), Echo).serve_forever()
  ```
  The board gives up on the echo after 10 s, so a server that does not echo (for example `openssl s_server`) does not hang the example.
  The files in `tls/` are dummies for this example only, and `tls/client.key` is a public key that only satisfies the module. The dummy certificates are valid from 2026-12-07 to 2036-12-04. The module does not check the validity dates of the server certificate: an expired and a not-yet-valid server certificate both connected (board, C3.5.2.7). The module needs a client certificate and key to verify the server (`P9=2`); the server does not have to check them. The module keeps them in its flash (certificate set 3): set `TLS_WRITE_CERTS=1` for one run to write `tls/*`, then remove it.
  The echo server on `TLS_HOST` must use a leaf signed by this CA, and start it again after a reboot. The CA key is not in the repository. To make a server certificate, make a new CA too, replace all 3 files in `tls/`, and run once with `TLS_WRITE_CERTS=1`. Make new files (replace `<TLS_HOST>` with the IP of the server):
  ```
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -sha256 -days 3650 -subj /CN=es-wifi-example-ca -keyout ca.key -out ca.pem
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=<TLS_HOST> -keyout server.key -out server.csr
  printf 'subjectAltName=IP:<TLS_HOST>' > san.txt
  openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -sha256 -days 3650 -extfile san.txt -out server.pem
  openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 -subj /CN=es-wifi-example-client -keyout client.pkcs8.key -out client.pem
  openssl rsa -in client.pkcs8.key -traditional -out client.key
  ```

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
