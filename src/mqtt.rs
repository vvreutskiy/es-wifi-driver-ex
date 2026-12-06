use crate::bus::Bus;
use crate::error::SocketError;
use crate::parser;
use crate::transport::DriverState;
use crate::{Control, EsWifi};
use core::net::SocketAddrV4;
use embassy_time::{Duration, Timer, with_timeout};
use futures_intrusive::sync::LocalMutexGuard;
use heapless::String;

/// The limit of each exchange with the module. A connect takes about 3 s, and a command takes
/// less than 50 ms. A wedged module never answers.
const MQTT_TIMEOUT: Duration = Duration::from_secs(10);

/// The topic that the connect sets with `PM=0`. The module has no good value for an empty topic.
const IDLE_TOPIC: &str = "es-wifi";

/// The longest message that the driver takes: the size of the buffer for the reply of `R0`.
const MAX_MESSAGE: usize = 1460;

/// The longest payload of one publish: the size of one `S3` chunk of a TCP write.
const MAX_PUBLISH: usize = 1200;

/// Read timeout of an MQTT session in ms (`R2`). Without it an empty read takes 5000 ms, and the
/// adapter stays locked for that time.
const READ_TIMEOUT_MS: u16 = 100;

/// The settings of an MQTT session. All text fields are printable ASCII (0x20 to 0x7E) with no
/// comma: the module splits the `PM` fields at commas. A bad field makes `mqtt_connect` return
/// `ConnectError` at once, before anything goes to the module.
///
/// The type has no `Debug`: the password must not reach a log by accident.
pub struct MqttConfig<'a> {
    /// Client id (`PM=5`), 1 to 24 bytes. The module takes a longer id without an error, and
    /// then stores garbage.
    pub client_id: &'a str,
    /// Keep-alive in seconds (`PM=6`). The module sends the ping by itself. 0: no ping.
    pub keep_alive_secs: u16,
    /// 0 to 3 topics to subscribe to (`PM=1`), each 1 to 64 bytes. The QoS is 0. The module has
    /// no command that clears a topic, so the driver sends all 3 `PM=1` indexes. It sends a copy
    /// of topic 0 for each unused index: the broker sees the same SUBSCRIBE again, and a message
    /// arrives once. With no topic, the driver sends the topic `"` for all 3, and the broker sees
    /// SUBSCRIBEs to the topic `"`: a message arrives when somebody publishes to that topic. Deny
    /// that topic in the broker ACL.
    pub subscribe: &'a [&'a str],
    /// User name (`PM=3`), 1 to 32 bytes. `Some` turns the login on (`PM=2,1`).
    pub user: Option<&'a str>,
    /// Password (`PM=4`), 1 to 32 bytes. Needs `user`. The module keeps it in plain text.
    pub password: Option<&'a str>,
}

/// `true` when `s` has `min` to `max` bytes, all printable ASCII, and no comma.
fn field_ok(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b',')
}

impl MqttConfig<'_> {
    fn valid(&self) -> bool {
        field_ok(self.client_id, 1, 24)
            && self.subscribe.len() <= 3
            && self.subscribe.iter().all(|t| field_ok(t, 1, 64))
            && self.user.is_none_or(|u| field_ok(u, 1, 32))
            && self
                .password
                .is_none_or(|p| self.user.is_some() && field_ok(p, 1, 32))
    }
}

impl<B> DriverState<B>
where
    B: Bus,
{
    /// Send a command and check the reply. A bus error is `Timeout`: the module does not
    /// answer, and the caller resets it. A bad reply is `err`.
    async fn mqtt_ok<const N: usize>(
        &mut self,
        command: String<N>,
        err: SocketError,
    ) -> Result<(), SocketError> {
        let mut response = [0u8; 128];
        let reply = self
            .at(command, &mut response, SocketError::Timeout)
            .await?;
        if parser::command_ok(reply) {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Set up an MQTT session on socket `handle` and connect. The module keeps the `PM` values
    /// from the last session, so the driver sends all of them each time. The driver never sends
    /// a bare `PM`: the module answers it with the password. `Timeout`: the module did not answer.
    pub(crate) async fn mqtt_setup(
        &mut self,
        handle: u8,
        broker: SocketAddrV4,
        config: &MqttConfig<'_>,
    ) -> Result<(), SocketError> {
        let err = SocketError::ConnectError;
        self.mqtt_ok(command!(8, "P0={}", handle), err).await?;
        self.mqtt_ok(command!(8, "P1=4"), err).await?;
        self.mqtt_ok(command!(32, "P3={}", broker.ip()), err)
            .await?;
        self.mqtt_ok(command!(16, "P4={}", broker.port()), err)
            .await?;
        self.mqtt_ok(command!(16, "PM=0,{}", IDLE_TOPIC), err)
            .await?;
        // All 3 indexes, because the module keeps them and no command clears one: an empty topic
        // makes it subscribe to `2`. An unused index gets a copy of topic 0 (one message, a
        // duplicate SUBSCRIBE), or `"` when there is no topic (a subscribe to the topic `"`).
        let unused = config.subscribe.first().copied().unwrap_or("\"");
        for i in 0..3 {
            let topic = config.subscribe.get(i).copied().unwrap_or(unused);
            self.mqtt_ok(command!(80, "PM=1,{},{}", i, topic), err)
                .await?;
        }
        let login = u8::from(config.user.is_some());
        self.mqtt_ok(command!(8, "PM=2,{}", login), err).await?;
        self.mqtt_ok(command!(48, "PM=3,{}", config.user.unwrap_or("")), err)
            .await?;
        self.mqtt_ok(command!(48, "PM=4,{}", config.password.unwrap_or("")), err)
            .await?;
        self.mqtt_ok(command!(40, "PM=5,{}", config.client_id), err)
            .await?;
        self.mqtt_ok(command!(16, "PM=6,{}", config.keep_alive_secs), err)
            .await?;
        let mut response = [0u8; 128];
        let reply = self
            .at(command!(8, "P6=1"), &mut response, SocketError::Timeout)
            .await?;
        let result = if parser::mqtt_connected(reply) {
            self.mqtt_ok(command!(16, "R2={}", READ_TIMEOUT_MS), err)
                .await
        } else {
            Err(err)
        };
        if matches!(result, Err(SocketError::ConnectError)) {
            // The module answered `P6=1`, so it can hold a session. Best effort.
            let _ = self.close(handle).await;
        }
        result
    }

    /// Publish `payload` to `topic`. `PM=0` goes out only when `cache`, the topic that `PM=0`
    /// set last, is another one.
    pub(crate) async fn mqtt_publish(
        &mut self,
        handle: u8,
        cache: &mut String<64>,
        topic: &str,
        payload: &[u8],
    ) -> Result<(), SocketError> {
        let err = SocketError::WriteError;
        self.mqtt_ok(command!(8, "P0={}", handle), err).await?;
        if cache.as_str() != topic {
            // Not known until the module says OK.
            cache.clear();
            self.mqtt_ok(command!(80, "PM=0,{}", topic), err).await?;
            cache.push_str(topic).map_err(|_| err)?;
        }
        if self.s3(payload).await? == payload.len() {
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Ask for one message. `Ok(None)`: no message. `Ok(Some(len))`: the length of the message,
    /// of which `min(len, buf.len())` bytes are in `buf`. A bus error is `Timeout`.
    pub(crate) async fn mqtt_receive(
        &mut self,
        handle: u8,
        buf: &mut [u8],
    ) -> Result<Option<usize>, SocketError> {
        let err = SocketError::ReadError;
        // The reply is 2 + data + 8 bytes. The bus read drops the bytes that do not fit.
        let mut response = [0u8; MAX_MESSAGE + 16];
        self.mqtt_ok(command!(8, "P0={}", handle), err).await?;
        // The read command goes out alone: the reply is the data.
        self.bus
            .write(&[b"R0\x0D\x0A"])
            .await
            .map_err(|_| SocketError::Timeout)?;
        let reply = self
            .receive(&mut response)
            .await
            .map_err(|_| SocketError::Timeout)?;
        let Some(data) = parser::udp_read(reply).map_err(|_| err)? else {
            return Ok(None);
        };
        if data.len() > MAX_MESSAGE {
            return Err(err);
        }
        let copied = data.len().min(buf.len());
        buf[..copied].copy_from_slice(&data[..copied]);
        Ok(Some(data.len()))
    }
}

/// A topic of a publish: a topic of a subscribe without the wildcards.
fn publish_topic_ok(topic: &str) -> bool {
    field_ok(topic, 1, 64) && !topic.contains(['+', '#'])
}

impl<B> EsWifi<B>
where
    B: Bus,
{
    /// Connect to an MQTT broker (plain TCP, no TLS) and subscribe to `config.subscribe`. The
    /// module has one MQTT client: a second call, while an [`EsWifiMqtt`] exists, returns
    /// `OpenError` at once after the adapter lock is free. All 4 sockets in use also return `OpenError`: the
    /// call does not wait for a slot, unlike TCP `connect`. After a drop, the call waits until `run` has closed the old session.
    /// The call also waits until `run` has joined the network.
    ///
    /// A bad address (`0.0.0.0`, `255.255.255.255`, port 0) or a bad `config` returns
    /// `ConnectError` at once, and the driver sends nothing. The connect takes about 3 s.
    /// A wrong password, a stopped broker or a closed port make the module stop answering:
    /// after 10 s the call returns `Timeout`, and the driver resets the module and joins the
    /// network again. That ends every socket, and the open ones return errors: drop them.
    ///
    /// Do not call [`EsWifi::utc_time`] before `mqtt_connect`: after it, the module did not
    /// answer `P6=1` in almost all board runs, and the call ended as `Timeout` with a reset. The
    /// cause is not known.
    ///
    /// The adapter is locked during the connect (up to 10 s). Do not drop the future (for
    /// example with `with_timeout`): the reply stays in the module and corrupts the next command.
    /// A dropped future also loses the socket slot for good, and can leave a live session in the
    /// module.
    pub async fn mqtt_connect(
        &self,
        broker: SocketAddrV4,
        config: &MqttConfig<'_>,
    ) -> Result<EsWifiMqtt<'_, B>, SocketError> {
        // Check first: a bad setting must not wait for the join and must not be sent.
        if !config.valid()
            || broker.ip().is_unspecified()
            || broker.ip().is_broadcast()
            || broker.port() == 0
        {
            return Err(SocketError::ConnectError);
        }
        loop {
            {
                let adapter = self.adapter.lock().await;
                if self.mqtt_owned.get() {
                    return Err(SocketError::OpenError);
                }
                // `mqtt` is set while `run` has not closed a dropped session yet.
                if adapter.joined && adapter.mqtt.is_none() {
                    return self.mqtt_open(adapter, broker, config).await;
                }
            }
            Timer::after(Duration::from_millis(100)).await;
        }
    }

    /// The connect, with the lock held from the check of `mqtt_owned` to the end.
    async fn mqtt_open(
        &self,
        mut adapter: LocalMutexGuard<'_, DriverState<B>>,
        broker: SocketAddrV4,
        config: &MqttConfig<'_>,
    ) -> Result<EsWifiMqtt<'_, B>, SocketError> {
        // Not `socket()`: it waits for ever, with the lock held.
        let handle = adapter
            .socket_pool
            .try_open()
            .ok_or(SocketError::OpenError)?;
        let generation = adapter.generation;
        let result = with_timeout(MQTT_TIMEOUT, adapter.mqtt_setup(handle, broker, config))
            .await
            .unwrap_or(Err(SocketError::Timeout));
        if let Err(e) = result {
            // An open slot needs two `close` calls to be free.
            adapter.socket_pool.close(handle);
            adapter.socket_pool.close(handle);
            if matches!(e, SocketError::Timeout) {
                // The module is wedged and does not answer `P6=0`: reset it.
                self.wedged(adapter).await;
            }
            return Err(e);
        }
        let session = EsWifiMqtt {
            handle,
            generation,
            topic: String::try_from(IDLE_TOPIC).unwrap_or_default(),
            wifi: self,
        };
        adapter.socket_pool.set_connected(handle);
        adapter.mqtt = Some((handle, generation));
        self.mqtt_owned.set(true);
        Ok(session)
    }
}

/// An MQTT session. A publish has QoS 1 and no retain. The messages that arrive have QoS 0.
/// Dropping the session disconnects it: `run` sends `P6=0`.
///
/// The module does not reconnect. When the broker goes away (a restart, for example), the
/// module stops answering. The next call returns `Timeout` after 10 s, and the driver resets
/// the module and joins the network again. That ends every socket. Drop the session and call
/// [`EsWifi::mqtt_connect`] again. Each TCP call that waits for the hung module takes about
/// 60 s and then fails, and the reset comes after it. Only an MQTT `Timeout` starts the reset.
///
/// After a reset, a disconnect or a rejoin, every call returns `SocketClosed`. Do not drop the
/// futures (for example with `with_timeout`): the reply stays in the module and corrupts the
/// next command.
pub struct EsWifiMqtt<'a, B>
where
    B: Bus + 'a,
{
    handle: u8,
    generation: u32,
    /// The topic that `PM=0` set last.
    topic: String<64>,
    wifi: &'a EsWifi<B>,
}

impl<'a, B> EsWifiMqtt<'a, B>
where
    B: Bus + 'a,
{
    /// Lock the adapter. The session works only in the generation of its connect, and while the
    /// module answers.
    async fn lock(&self) -> Result<LocalMutexGuard<'a, DriverState<B>>, SocketError> {
        let adapter = self.wifi.adapter.lock().await;
        if !adapter.joined || adapter.generation != self.generation {
            return Err(SocketError::SocketClosed);
        }
        Ok(adapter)
    }

    /// Give `result` back. After a `Timeout`, reset the module first.
    async fn finish<T>(
        &self,
        adapter: LocalMutexGuard<'a, DriverState<B>>,
        result: Result<T, SocketError>,
    ) -> Result<T, SocketError> {
        if matches!(result, Err(SocketError::Timeout)) {
            self.wifi.wedged(adapter).await;
        }
        result
    }

    /// Publish `payload` (1 to 1200 bytes) to `topic` (1 to 64 bytes, printable ASCII, no
    /// `,` `+` `#`). The driver sends the topic (`PM=0`) only when it is not the last one sent.
    /// A bad topic or payload returns `WriteError` at once, and the driver sends nothing. `Ok`
    /// means that the module took the message, not that the broker did.
    ///
    /// The adapter is locked for the call, which takes about 50 ms.
    pub async fn publish(&mut self, topic: &str, payload: &[u8]) -> Result<(), SocketError> {
        if !publish_topic_ok(topic) || payload.is_empty() || payload.len() > MAX_PUBLISH {
            return Err(SocketError::WriteError);
        }
        let mut adapter = self.lock().await?;
        let result = with_timeout(
            MQTT_TIMEOUT,
            adapter.mqtt_publish(self.handle, &mut self.topic, topic, payload),
        )
        .await
        .unwrap_or(Err(SocketError::Timeout));
        self.finish(adapter, result).await
    }

    /// Ask the module once for a message (about 0.13 s when there is none). `Ok(None)`: no
    /// message. `Ok(Some(len))`: the length of the message, of which `min(len, buf.len())`
    /// bytes are in `buf`. The module sends no topic, and one message for each call, in order.
    /// An empty message is lost. A message of more than 1460 bytes can return `ReadError` (not
    /// seen on the board); 2000 bytes gave `Timeout` and a reset of the module. Set
    /// `message_size_limit` in the broker. Call it again after a pause, for example with a `Timer`.
    ///
    /// The adapter is locked for the call.
    pub async fn receive_into(&mut self, buf: &mut [u8]) -> Result<Option<usize>, SocketError> {
        let mut adapter = self.lock().await?;
        let result = with_timeout(MQTT_TIMEOUT, adapter.mqtt_receive(self.handle, buf))
            .await
            .unwrap_or(Err(SocketError::Timeout));
        self.finish(adapter, result).await
    }
}

impl<B> Drop for EsWifiMqtt<'_, B>
where
    B: Bus,
{
    fn drop(&mut self) {
        self.wifi.mqtt_owned.set(false);
        let _ = self.wifi.control.try_send(Control::Close(self.handle));
    }
}
