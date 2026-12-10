use nom::{
    IResult, Parser,
    branch::alt,
    bytes::complete::{tag, take_till1, take_until},
    character::complete::char,
    character::streaming::{crlf, digit1},
    error::ErrorKind,
};

use core::net::{IpAddr, Ipv4Addr, SocketAddr};

fn ok(i: &[u8]) -> IResult<&[u8], &[u8]> {
    tag(&b"OK\r\n"[..]).parse(i)
}

fn error(i: &[u8]) -> IResult<&[u8], &[u8]> {
    tag(&b"ERROR\r\n"[..]).parse(i)
}

fn prompt(i: &[u8]) -> IResult<&[u8], &[u8]> {
    tag(&b"> "[..]).parse(i)
}

fn crlf_tag(i: &[u8]) -> IResult<&[u8], &[u8]> {
    tag(&b"\r\n"[..]).parse(i)
}

// Skips everything up to and including "ERROR\r\n".
fn skip_to_error(i: &[u8]) -> IResult<&[u8], &[u8]> {
    let (i, _) = take_until(&b"ERROR"[..]).parse(i)?;
    error(i)
}

#[derive(Debug)]
pub(crate) enum JoinResponse {
    Ok(IpAddr),
    JoinError,
}

// [JOIN   ] my-ssid,192.168.1.174,0,0
fn join(i: &[u8]) -> IResult<&[u8], JoinResponse> {
    let (i, _) = tag(&b"[JOIN   ] "[..]).parse(i)?;
    let (i, line) = take_until(&b"\r\n"[..]).parse(i)?;
    // The SSID can contain a comma: take the IP from the end of the line.
    let ip = line
        .strip_suffix(b",0,0")
        .and_then(|l| l.rsplit(|&b| b == b',').next())
        .and_then(|field| core::str::from_utf8(field).ok()?.parse::<Ipv4Addr>().ok())
        .ok_or(nom::Err::Error(nom::error::Error::new(i, ErrorKind::Verify)))?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    Ok((i, JoinResponse::Ok(IpAddr::V4(ip))))
}

// [JOIN   ] my-ssid
// [JOIN   ] Failed
fn join_error(i: &[u8]) -> IResult<&[u8], JoinResponse> {
    let (i, _) = skip_to_error(i)?;
    Ok((i, JoinResponse::JoinError))
}

pub(crate) fn join_response(i: &[u8]) -> IResult<&[u8], JoinResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, response) = alt((join, join_error)).parse(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, response))
}

#[derive(Debug)]
pub(crate) enum ConnectResponse {
    Ok,
    Error,
}

fn connected(i: &[u8]) -> IResult<&[u8], ConnectResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, _) = tag(&b"[TCP  RC] Connecting to "[..]).parse(i)?;
    let (i, _) = take_until(&b"\r\n"[..]).parse(i)?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, ConnectResponse::Ok))
}

// The reply of `P6=1` on a TLS socket (`P1=3`): the same as `connected`, with another tag.
fn tls_connected(i: &[u8]) -> IResult<&[u8], ConnectResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, _) = tag(&b"[TCP SSL] Connecting to "[..]).parse(i)?;
    let (i, _) = take_until(&b"\x0D\x0A"[..]).parse(i)?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, ConnectResponse::Ok))
}

fn connection_failure(i: &[u8]) -> IResult<&[u8], ConnectResponse> {
    let (i, _) = skip_to_error(i)?;
    Ok((i, ConnectResponse::Error))
}

pub(crate) fn connect_response(i: &[u8]) -> IResult<&[u8], ConnectResponse> {
    alt((connected, tls_connected, connection_failure)).parse(i)
}

#[derive(Debug)]
pub(crate) enum CloseResponse {
    Ok,
    Error,
}

fn closed(i: &[u8]) -> IResult<&[u8], CloseResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, CloseResponse::Ok))
}

fn close_error(i: &[u8]) -> IResult<&[u8], CloseResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, _) = skip_to_error(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, CloseResponse::Error))
}

pub(crate) fn close_response(i: &[u8]) -> IResult<&[u8], CloseResponse> {
    alt((closed, close_error)).parse(i)
}

#[derive(Debug)]
pub(crate) enum WriteResponse {
    Ok(usize),
    Error,
    /// The peer did not take the data within the `PY` time.
    Timeout,
}

fn write_ok(i: &[u8]) -> IResult<&[u8], WriteResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, len) = parse_usize(i)?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, WriteResponse::Ok(len)))
}

fn write_error(i: &[u8]) -> IResult<&[u8], WriteResponse> {
    let (i, _) = crlf_tag(i)?;
    let (i, _) = tag(&b"-1"[..]).parse(i)?;
    let (i, _) = crlf_tag(i)?;
    let (i, _) = ok(i)?;
    let (i, _) = prompt(i)?;
    Ok((i, WriteResponse::Error))
}

/// The reply of an `S3` that the peer did not take within `PY` ms. Every later `S3` on the dead
/// connection gets the same reply.
fn write_timeout(i: &[u8]) -> IResult<&[u8], WriteResponse> {
    let (i, _) = tag(&b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> "[..]).parse(i)?;
    Ok((i, WriteResponse::Timeout))
}

pub(crate) fn write_response(i: &[u8]) -> IResult<&[u8], WriteResponse> {
    alt((write_ok, write_error, write_timeout)).parse(i)
}

#[derive(Debug)]
pub enum ReadResponse<'a> {
    Ok(&'a [u8]),
    Err,
}

pub fn parse_response(input: &[u8]) -> IResult<&[u8], ReadResponse<'_>> {
    let (input, _) = crlf(input)?;

    const OK: &[u8] = b"\r\nOK\r\n> ";
    const ERROR: &[u8] = b"-1\r\nERROR\r\n> ";

    if input.len() >= OK.len() && &input[input.len() - OK.len()..] == OK {
        Ok((&[], ReadResponse::Ok(&input[..input.len() - OK.len()])))
    } else if input.len() >= ERROR.len() && &input[input.len() - ERROR.len()..] == ERROR {
        Ok((&[], ReadResponse::Err))
    } else {
        Err(nom::Err::Failure(nom::error::Error::new(
            input,
            ErrorKind::IsNot,
        )))
    }
}

pub fn parse_usize(input: &[u8]) -> IResult<&[u8], usize> {
    let (input, digits) = digit1(input)?;
    let num = atoi_usize(digits).unwrap();
    Ok((input, num))
}

pub(crate) fn ascii_to_digit(character: u8) -> Option<u8> {
    match character {
        b'0' => Some(0),
        b'1' => Some(1),
        b'2' => Some(2),
        b'3' => Some(3),
        b'4' => Some(4),
        b'5' => Some(5),
        b'6' => Some(6),
        b'7' => Some(7),
        b'8' => Some(8),
        b'9' => Some(9),
        _ => None,
    }
}

pub(crate) fn atoi_usize(digits: &[u8]) -> Option<usize> {
    let mut num: usize = 0;
    let len = digits.len();
    for (i, digit) in digits.iter().enumerate() {
        let digit = ascii_to_digit(*digit)? as usize;
        let mut exp = 1;
        for _ in 0..(len - i - 1) {
            exp *= 10;
        }
        num += exp * digit;
    }
    Some(num)
}

/// A command reply is good when it ends with the OK prompt and has no error. The module can put
/// status text, such as "[TCP SVR] Waiting on connection ...", before the OK.
pub(crate) fn command_ok(reply: &[u8]) -> bool {
    reply.ends_with(b"\r\nOK\r\n> ") && !reply.windows(5).any(|w| w == b"ERROR")
}

/// Parse the reply of `P?` and return the address of the client, when one is connected.
///
/// Idle:      `\r\n0,0.0.0.0,8080,0.0.0.0,0,1,0,...\r\nOK\r\n> `
/// Connected: `\r\n0,192.168.100.101,8080,0.0.0.0,54885,1,0,...\r\nOK\r\n> `
/// The fields are: transport, remote IP, local port, client IP, remote port, ...
pub(crate) fn p_status(reply: &[u8]) -> Option<SocketAddr> {
    let line = reply.strip_prefix(b"\r\n")?;
    let line = &line[..line.windows(2).position(|w| w == b"\r\n")?];
    let mut fields = line.split(|b| *b == b',').skip(1);
    let ip: Ipv4Addr = core::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let port: u16 = core::str::from_utf8(fields.nth(2)?).ok()?.parse().ok()?;
    if ip.is_unspecified() {
        None
    } else {
        Some(SocketAddr::new(IpAddr::V4(ip), port))
    }
}

/// Parse the reply of `P6=1` on a UDP client: the local port, such as in
/// `\x0D\x0A[UDP  RC] Socket opened on port 8089\x0D\x0AOK\x0D\x0A> `. Any other reply gives `None`.
pub(crate) fn udp_opened(reply: &[u8]) -> Option<u16> {
    let port = reply
        .strip_prefix(b"\x0D\x0A[UDP  RC] Socket opened on port ")?
        .strip_suffix(b"\x0D\x0AOK\x0D\x0A> ")?;
    // `parse` alone would accept a sign.
    if port.is_empty() || !port.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(port).ok()?.parse().ok()
}

/// The reply of `P5=1` on a UDP server. Other text, such as the TCP server text, is not good.
pub(crate) fn udp_server_started(reply: &[u8]) -> bool {
    reply
        == b"\x0D\x0A[UDP TSK] Setup\x0D\x0A[UDP SVR] Waiting on connection ...\x0D\x0AOK\x0D\x0A> "
}

/// Parse the reply of `R0` on a UDP socket. `Ok(Some(data))` is a datagram. `Ok(None)` is
/// "no datagram": the module sends `OK\x0D\x0A> ` when its read timeout ends, or the empty data
/// reply `\x0D\x0A\x0D\x0AOK\x0D\x0A> `. Any other reply is an error.
pub(crate) fn udp_read(reply: &[u8]) -> Result<Option<&[u8]>, ()> {
    if reply == b"OK\x0D\x0A> " {
        return Ok(None);
    }
    let data = reply
        .strip_prefix(b"\x0D\x0A")
        .and_then(|r| r.strip_suffix(b"\x0D\x0AOK\x0D\x0A> "))
        .ok_or(())?;
    Ok(if data.is_empty() { None } else { Some(data) })
}

/// The reply of `P6=1` on an MQTT socket (`P1=4`), for example
/// `\x0D\x0A[MQTT   ] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> `.
pub(crate) fn mqtt_connected(reply: &[u8]) -> bool {
    reply.starts_with(b"\x0D\x0A[MQTT   ] Connecting to ") && command_ok(reply)
}

/// The first line of a good reply, such as `1` in `\r\n1\r\nOK\r\n> `.
fn value_line(reply: &[u8]) -> Option<&[u8]> {
    if !command_ok(reply) {
        return None;
    }
    let line = reply.strip_prefix(b"\r\n")?;
    Some(&line[..line.windows(2).position(|w| w == b"\r\n")?])
}

/// Parse the reply of `CS`: `Some(true)` when the module is connected, `None` when the command
/// failed. Any other value in a good reply counts as not connected.
pub(crate) fn cs_status(reply: &[u8]) -> Option<bool> {
    value_line(reply).map(|line| line == b"1")
}

/// Parse the reply of `CR`: the RSSI in dB, or 0 when no access point is associated.
pub(crate) fn cr_rssi(reply: &[u8]) -> Option<i16> {
    core::str::from_utf8(value_line(reply)?).ok()?.parse().ok()
}

/// Parse the reply of `GT`: one number, such as `\x0D\x0A1796565838\x0D\x0AOK\x0D\x0A> `.
pub(crate) fn gt_value(reply: &[u8]) -> Option<u64> {
    let line = value_line(reply)?;
    // `parse` alone would accept a sign.
    if line.is_empty() || !line.iter().all(u8::is_ascii_digit) {
        return None;
    }
    z_number(line)
}

/// Parse the reply of `D0`: one IPv4 address and nothing else, such as
/// `\x0D\x0A8.6.112.0\x0D\x0AOK\x0D\x0A> `. An error reply or extra text gives `None`.
pub(crate) fn d0_addr(reply: &[u8]) -> Option<Ipv4Addr> {
    let line = reply
        .strip_prefix(b"\x0D\x0A")?
        .strip_suffix(b"\x0D\x0AOK\x0D\x0A> ")?;
    core::str::from_utf8(line).ok()?.parse().ok()
}

/// Parse the reply of `F0`: one line `#001,"ssid",BSSID,rssi,rate,type,security,band,channel`
/// for each access point. A line that does not parse is skipped. Returns the 10 strongest.
/// `None` for an error reply or a reply that is not text lines.
///
/// A reply without the OK prompt was cut by the read buffer: its last, cut line is dropped.
/// A neighbour can name its network `ERROR`, so only the end of the reply is checked.
/// With `channel`, only the access points on that channel stay.
pub(crate) fn f0_access_points(
    reply: &[u8],
    channel: Option<u8>,
) -> Option<heapless::Vec<crate::AccessPoint, { crate::MAX_ACCESS_POINTS }>> {
    if reply.ends_with(b"ERROR\x0D\x0A> ") {
        return None;
    }
    let rest = reply.strip_prefix(b"\x0D\x0A")?;
    let mut aps = heapless::Vec::new();
    // An empty scan is `OK` and the prompt. The second form is the one of `R0`.
    if rest == b"OK\x0D\x0A> " || rest == b"\x0D\x0AOK\x0D\x0A> " {
        return Some(aps);
    }
    let lines = match rest.strip_suffix(b"\x0D\x0AOK\x0D\x0A> ") {
        Some(lines) => lines,
        None => &rest[..rest.windows(2).rposition(|w| w == b"\x0D\x0A").unwrap_or(0)],
    };
    let mut any_line = false;
    let mut any_ap = false;
    for line in lines.split(|b| *b == b'\x0A') {
        any_line |= !line.is_empty();
        // The last line has no CR: the end of the reply was cut off before it.
        let line = line.strip_suffix(b"\x0D").unwrap_or(line);
        let Some(ap) = f0_line(line) else {
            continue;
        };
        any_ap = true;
        // The `F3` filter lets some access points of other channels through (board).
        if channel.is_some_and(|c| c != ap.channel) {
            continue;
        }
        push_strongest(&mut aps, ap);
    }
    // Lines but no access point: a reply in another format, not an empty scan.
    (any_ap || !any_line).then_some(aps)
}

/// Add `ap`. When the list is full, it replaces the weakest access point if it is stronger.
pub(crate) fn push_strongest(
    aps: &mut heapless::Vec<crate::AccessPoint, { crate::MAX_ACCESS_POINTS }>,
    ap: crate::AccessPoint,
) {
    if let Err(ap) = aps.push(ap)
        && let Some(weakest) = aps.iter_mut().min_by_key(|a| a.rssi)
        && ap.rssi > weakest.rssi
    {
        *weakest = ap;
    }
}

/// Add `ap` as `push_strongest` does, but a BSSID that is in the list keeps its stronger record.
pub(crate) fn merge_access_point(
    aps: &mut heapless::Vec<crate::AccessPoint, { crate::MAX_ACCESS_POINTS }>,
    ap: crate::AccessPoint,
) {
    match aps.iter_mut().find(|a| a.bssid == ap.bssid) {
        // The whole record: an access point that changed channel keeps its new channel.
        Some(old) => {
            if ap.rssi > old.rssi {
                *old = ap;
            }
        }
        None => push_strongest(aps, ap),
    }
}

/// Parse one line of the `F0` reply. The SSID is quoted and can contain commas and quotes, so
/// the fields are split from the end.
fn f0_line(line: &[u8]) -> Option<crate::AccessPoint> {
    let line = line.strip_prefix(b"#")?;
    let (_index, line) = line.split_at(line.iter().position(|b| *b == b',')? + 1);
    let mut fields = line.rsplitn(8, |b| *b == b',');
    let channel = fields.next()?;
    let (_band, security, _type) = (fields.next()?, fields.next()?, fields.next()?);
    let (_rate, rssi, bssid, ssid) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    let ssid = ssid.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    Some(crate::AccessPoint {
        ssid: heapless::String::try_from(core::str::from_utf8(ssid).ok()?).ok()?,
        bssid: z_mac(bssid)?,
        rssi: z_number(rssi)?,
        channel: z_number(channel)?,
        security: heapless::String::try_from(core::str::from_utf8(security).ok()?).ok()?,
    })
}

/// Parse the reply of `T0` for one ping: `\x0D\x0A<ip>,<ms>\x0D\x0AOK\x0D\x0A> `.
/// `Ok(Some(ms))` is a reply, `Ok(None)` is `<ip>,Timeout`. Any other reply, such as
/// `Not connected` with `ERROR`, is `Err`.
pub(crate) fn t0_ms(reply: &[u8]) -> Result<Option<u32>, ()> {
    let line = reply
        .strip_prefix(b"\x0D\x0A")
        .and_then(|r| r.strip_suffix(b"\x0D\x0AOK\x0D\x0A> "))
        .ok_or(())?;
    let comma = line.iter().rposition(|b| *b == b',').ok_or(())?;
    let (host, value) = (&line[..comma], &line[comma + 1..]);
    z_number::<Ipv4Addr>(host).ok_or(())?;
    if value == b"Timeout" {
        return Ok(None);
    }
    if !value.iter().all(u8::is_ascii_digit) {
        return Err(());
    }
    z_number(value).map(Some).ok_or(())
}

fn i_field(i: &[u8]) -> IResult<&[u8], &[u8]> {
    let (i, field) = take_till1(|b| b == b',').parse(i)?;
    let (i, _) = char(',')(i)?;
    Ok((i, field))
}

fn i_string(field: &[u8]) -> Option<heapless::String<32>> {
    heapless::String::try_from(core::str::from_utf8(field).ok()?).ok()
}

/// Parse the reply of `I?`: 7 fields, separated by commas, in this order: product ID,
/// firmware, API, stack and RTOS revisions, CPU clock in Hz, product name.
pub(crate) fn i_info(reply: &[u8]) -> Option<crate::AppInfo> {
    let line = value_line(reply)?;
    let (rest, (product_id, firmware, api, stack, rtos)) =
        (i_field, i_field, i_field, i_field, i_field).parse(line).ok()?;
    let (name, clock) = i_field(rest).ok()?;
    Some(crate::AppInfo {
        product_id: i_string(product_id)?,
        firmware: i_string(firmware)?,
        api: i_string(api)?,
        stack: i_string(stack)?,
        rtos: i_string(rtos)?,
        cpu_clock_hz: core::str::from_utf8(clock).ok()?.parse().ok()?,
        product_name: i_string(name)?,
    })
}

fn z_number<T: core::str::FromStr>(field: &[u8]) -> Option<T> {
    core::str::from_utf8(field).ok()?.parse().ok()
}

/// Parse a MAC address such as `C4:7F:51:8D:17:83`.
fn z_mac(field: &[u8]) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = field.split(|b| *b == b':');
    for byte in &mut mac {
        let part = parts.next().filter(|p| p.len() == 2)?;
        *byte = u8::from_str_radix(core::str::from_utf8(part).ok()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Parse the reply of `Z?`: 10 fields, separated by commas, then the product name.
/// Firmware C3.5.2.7 sends 2 fields between the WPS pin and the MAC. The manual shows 1.
pub(crate) fn z_settings(reply: &[u8]) -> Option<crate::SystemSettings> {
    let line = value_line(reply)?;
    let (rest, (configuration, wps_pin, reserved1, reserved2, mac, ap_ip)) =
        (i_field, i_field, i_field, i_field, i_field, i_field).parse(line).ok()?;
    let (name, (ps_mode, radio_mode, beacon, previous_beacon)) =
        (i_field, i_field, i_field, i_field).parse(rest).ok()?;
    let raw = |f| heapless::String::try_from(core::str::from_utf8(f).ok()?).ok();
    Some(crate::SystemSettings {
        configuration: z_number(configuration)?,
        wps_pin: raw(wps_pin)?,
        reserved: [raw(reserved1)?, raw(reserved2)?],
        mac: z_mac(mac)?,
        ap_ip: z_number(ap_ip)?,
        power_save_mode: z_number(ps_mode)?,
        radio_mode: z_number(radio_mode)?,
        current_beacon: z_number(beacon)?,
        previous_beacon: z_number(previous_beacon)?,
        product_name: i_string(name)?,
    })
}

/// Parse the reply of `Z5`: the MAC address, such as `C4:7F:51:8D:17:83`.
pub(crate) fn z5_mac(reply: &[u8]) -> Option<[u8; 6]> {
    z_mac(value_line(reply)?)
}

/// Parse the reply of `C?`:
/// `ssid,password,security,dhcp,ipver,ip,netmask,gateway,dns1,dns2,retries,autoconnect,auth,country,status`.
/// The password is in plain text and the SSID can have a comma, so the fields are counted from
/// the end, and the first two are not read. `command_ok` is not used: the password can hold
/// the text `ERROR`.
pub(crate) fn c_info(reply: &[u8]) -> Option<crate::NetworkInfo> {
    let line = reply
        .strip_prefix(b"\x0D\x0A")?
        .strip_suffix(b"\x0D\x0AOK\x0D\x0A> ")?;
    let flag = |f: &[u8]| match f {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    };
    let mut fields = line.rsplit(|b| *b == b',');
    let joined = flag(fields.next()?)?;
    let mut fields = fields.skip(4);
    let dns2 = z_number(fields.next()?)?;
    let dns1 = z_number(fields.next()?)?;
    let gateway = z_number(fields.next()?)?;
    let netmask = z_number(fields.next()?)?;
    let ip = z_number(fields.next()?)?;
    let dhcp = flag(fields.nth(1)?)?;
    // The SSID and the password must exist.
    fields.nth(2)?;
    Some(crate::NetworkInfo { dhcp, ip, netmask, gateway, dns1, dns2, joined })
}

#[cfg(test)]
mod tests {
    use core::net::Ipv4Addr;

    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.5).
    const I_REPLY: &[u8] = b"\x0D\x0AISM43362-M3G-L44-SPI,C3.5.2.5.STM,v3.5.2,v1.4.0.rc1,v8.2.1,120000000,Inventek eS-WiFi\x0D\x0AOK\x0D\x0A> ";

    #[test]
    fn test_i_info() {
        let info = super::i_info(I_REPLY).unwrap();
        assert_eq!(info.product_id, "ISM43362-M3G-L44-SPI");
        assert_eq!(info.firmware, "C3.5.2.5.STM");
        assert_eq!(info.api, "v3.5.2");
        assert_eq!(info.stack, "v1.4.0.rc1");
        assert_eq!(info.rtos, "v8.2.1");
        assert_eq!(info.cpu_clock_hz, 120_000_000);
        assert_eq!(info.product_name, "Inventek eS-WiFi");
    }

    #[test]
    fn test_i_info_malformed() {
        assert!(super::i_info(b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ").is_none());
        // Too few fields.
        assert!(super::i_info(b"\x0D\x0Aa,b,c,d,e,1\x0D\x0AOK\x0D\x0A> ").is_none());
        // An empty field.
        assert!(super::i_info(b"\x0D\x0Aa,,c,d,e,1,n\x0D\x0AOK\x0D\x0A> ").is_none());
        // The clock is not a number.
        assert!(super::i_info(b"\x0D\x0Aa,b,c,d,e,x,n\x0D\x0AOK\x0D\x0A> ").is_none());
        // A field longer than 32 bytes.
        let long = b"\x0D\x0Aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa,b,c,d,e,1,n\x0D\x0AOK\x0D\x0A> ";
        assert!(super::i_info(long).is_none());
    }

    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.7), not joined.
    const Z_REPLY: &[u8] = b"\x0D\x0A1,00000000,0000,0000,C4:7F:51:8D:17:83,192.168.10.1,0,0,0,0,Inventek eS-WiFi\x0D\x0AOK\x0D\x0A> ";

    #[test]
    fn test_z_settings() {
        let s = super::z_settings(Z_REPLY).unwrap();
        assert_eq!(s.configuration, 1);
        assert_eq!(s.wps_pin, "00000000");
        assert_eq!(s.reserved, ["0000", "0000"]);
        assert_eq!(s.mac, [0xC4, 0x7F, 0x51, 0x8D, 0x17, 0x83]);
        assert_eq!(s.ap_ip, core::net::Ipv4Addr::new(192, 168, 10, 1));
        assert_eq!(s.power_save_mode, 0);
        assert_eq!(s.radio_mode, 0);
        assert_eq!(s.current_beacon, 0);
        assert_eq!(s.previous_beacon, 0);
        assert_eq!(s.product_name, "Inventek eS-WiFi");
    }

    #[test]
    fn test_z_settings_malformed() {
        let z = |line: &[u8]| {
            let mut reply = heapless::Vec::<u8, 128>::new();
            reply.extend_from_slice(b"\x0D\x0A").unwrap();
            reply.extend_from_slice(line).unwrap();
            reply.extend_from_slice(b"\x0D\x0AOK\x0D\x0A> ").unwrap();
            super::z_settings(&reply)
        };
        assert!(super::z_settings(b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ").is_none());
        // The manual format: 1 field less than the real reply.
        assert!(z(b"1,00000000,0000,C4:7F:51:8D:17:83,192.168.10.1,0,0,0,0,n").is_none());
        // No product name.
        assert!(z(b"1,00000000,0000,0000,C4:7F:51:8D:17:83,192.168.10.1,0,0,0,0").is_none());
        // Bad MAC: too short, too long, not hex.
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17,192.168.10.1,0,0,0,0,n").is_none());
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17:83:00,192.168.10.1,0,0,0,0,n").is_none());
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17:XY,192.168.10.1,0,0,0,0,n").is_none());
        // Bad IP and a field that is not a number.
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17:83,192.168.10,0,0,0,0,n").is_none());
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17:83,192.168.10.1,x,0,0,0,n").is_none());
        // The good line passes, so the cases above fail for the given reason.
        assert!(z(b"1,0,0,0,C4:7F:51:8D:17:83,192.168.10.1,0,0,0,0,n").is_some());
    }

    // The CS and CR replies are inferred from the ST driver, not captured from a board.
    #[test]
    fn test_cs_status() {
        assert_eq!(super::cs_status(b"\r\n1\r\nOK\r\n> "), Some(true));
        assert_eq!(super::cs_status(b"\r\n0\r\nOK\r\n> "), Some(false));
        assert_eq!(super::cs_status(b"\r\n\r\nOK\r\n> "), Some(false));
        assert_eq!(super::cs_status(b"\r\n-1\r\nERROR\r\n> "), None);
        assert_eq!(super::cs_status(b"\r\n1\r\n"), None);
    }

    #[test]
    fn test_cr_rssi() {
        assert_eq!(super::cr_rssi(b"\r\n-57\r\nOK\r\n> "), Some(-57));
        assert_eq!(super::cr_rssi(b"\r\n0\r\nOK\r\n> "), Some(0));
        assert_eq!(super::cr_rssi(b"\r\nabc\r\nOK\r\n> "), None);
        assert_eq!(super::cr_rssi(b"\r\n-1\r\nERROR\r\n> "), None);
    }

    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.7): `S3` to a peer that takes no data.
    #[test]
    fn test_write_response_timeout() {
        assert!(matches!(
            super::write_response(b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> "),
            Ok((_, super::WriteResponse::Timeout))
        ));
        assert!(matches!(
            super::write_response(b"\x0D\x0A-1\x0D\x0AOK\x0D\x0A> "),
            Ok((_, super::WriteResponse::Error))
        ));
    }

    // `GT` replies, captured from the same board: the time after the join, and the uptime before.
    #[test]
    fn test_gt_value() {
        assert_eq!(
            super::gt_value(b"\x0D\x0A1796565838\x0D\x0AOK\x0D\x0A> "),
            Some(1796565838)
        );
        assert_eq!(super::gt_value(b"\x0D\x0A1\x0D\x0AOK\x0D\x0A> "), Some(1));
        assert_eq!(super::gt_value(b"\x0D\x0A0\x0D\x0AOK\x0D\x0A> "), Some(0));
    }

    #[test]
    fn test_gt_value_rejects_bad_replies() {
        let bad: [&[u8]; 6] = [
            b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ",
            b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A-5\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A+5\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A12a\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A123456789012345678901\x0D\x0AOK\x0D\x0A> ",
        ];
        for reply in bad {
            assert_eq!(super::gt_value(reply), None, "{reply:?}");
        }
    }

    // The D0 replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
    const D0_NAME: &[u8] = b"\x0D\x0A8.6.112.0\x0D\x0AOK\x0D\x0A> "; // D0=example.com
    const D0_NOT_FOUND: &[u8] =
        b"\x0D\x0A[DNS  LU] Host not found nonexistent.invalid\x0D\x0AERROR\x0D\x0A> ";
    const D0_LITERAL: &[u8] = b"\x0D\x0A1.2.3.4\x0D\x0AOK\x0D\x0A> "; // D0=1.2.3.4
    const D0_EMPTY: &[u8] = b"\x0D\x0A1.2.3.4,,,\x0D\x0AOK\x0D\x0A> "; // D0= (stale P3)

    #[test]
    fn test_d0_addr() {
        assert_eq!(super::d0_addr(D0_NAME), Some(Ipv4Addr::new(8, 6, 112, 0)));
        assert_eq!(super::d0_addr(D0_LITERAL), Some(Ipv4Addr::new(1, 2, 3, 4)));
    }

    #[test]
    fn test_d0_addr_rejects_bad_replies() {
        let bad: [&[u8]; 10] = [
            D0_NOT_FOUND,
            D0_EMPTY,
            b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ",
            b"\x0D\x0A[DNS  LU] 1.2.3.4\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A1.2.3.4\x0D\x0A5.6.7.8\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A256.1.1.1\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A1.2.3.4\x0D\x0AOK",
            b"\x0D\x0A1.2.3.4 \x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A 1.2.3.4\x0D\x0AOK\x0D\x0A> ",
        ];
        for reply in bad {
            assert_eq!(super::d0_addr(reply), None, "{reply:?}");
        }
    }

    // The replies below were captured from a B-L475E-IOT01A board (firmware C3.5.2.5).
    #[test]
    fn test_p_status_idle() {
        let reply = b"\r\n0,0.0.0.0,8080,0.0.0.0,0,1,0,1,1,0,1,3000\r\nOK\r\n> ";
        assert_eq!(super::p_status(reply), None);
    }

    #[test]
    fn test_p_status_connected() {
        let reply = b"\r\n0,192.168.100.101,8080,0.0.0.0,54885,1,0,1,1,0,1,3000\r\nOK\r\n> ";
        let peer = super::p_status(reply).unwrap();
        assert_eq!(peer.to_string(), "192.168.100.101:54885");
    }

    #[test]
    fn test_p_status_malformed() {
        assert_eq!(super::p_status(b"\r\nERROR\r\n> "), None);
        assert_eq!(super::p_status(b""), None);
    }

    // The UDP replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined.
    const UDP_OPENED: &[u8] = b"\x0D\x0A[UDP  RC] Socket opened on port 8089\x0D\x0AOK\x0D\x0A> ";
    const UDP_SERVER: &[u8] =
        b"\x0D\x0A[UDP TSK] Setup\x0D\x0A[UDP SVR] Waiting on connection ...\x0D\x0AOK\x0D\x0A> ";
    const UDP_NO_DATA: &[u8] = b"OK\x0D\x0A> ";
    // P? of a UDP client, of an idle UDP server, and of a UDP server after a read.
    const P_UDP_CLIENT: &[u8] =
        b"\x0D\x0A1,0.0.0.0,0,192.168.100.102,8089,0,0,1,0,0,0,7200000\x0D\x0AOK\x0D\x0A> ";
    const P_UDP_IDLE: &[u8] =
        b"\x0D\x0A1,0.0.0.0,8091,0.0.0.0,0,0,1,1,0,0,0,7200000\x0D\x0AOK\x0D\x0A> ";
    const P_UDP_READ: &[u8] =
        b"\x0D\x0A1,192.168.100.102,8091,192.168.100.101,50001,0,1,1,0,0,0,7200000\x0D\x0AOK\x0D\x0A> ";

    #[test]
    fn test_udp_opened() {
        assert_eq!(super::udp_opened(UDP_OPENED), Some(8089));
    }

    #[test]
    fn test_udp_opened_rejects_bad_replies() {
        let bad: [&[u8]; 9] = [
            b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ",
            b"\x0D\x0A[TCP  RC] Connecting to 1.2.3.4:80\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[UDP RC] Socket opened on port 8089\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[UDP  RC] Socket opened on port 8089\x0D\x0AOK\x0D\x0A>",
            b"\x0D\x0A[UDP  RC] Socket opened on port 8089\x0D\x0AERROR\x0D\x0A> ",
            b"\x0D\x0A[UDP  RC] Socket opened on port 70000\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[UDP  RC] Socket opened on port \x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[UDP  RC] Socket opened on port 8089 x\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[UDP  RC] Socket opened on port +80\x0D\x0AOK\x0D\x0A> ",
        ];
        for reply in bad {
            assert_eq!(super::udp_opened(reply), None, "{reply:?}");
        }
    }

    #[test]
    fn test_udp_server_started() {
        assert!(super::udp_server_started(UDP_SERVER));
        assert!(!super::udp_server_started(b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> "));
        assert!(!super::udp_server_started(
            b"\x0D\x0A[TCP TSK] Multi-Accept Setup\x0D\x0A[TCP SVR] Waiting on connection ...\x0D\x0AOK\x0D\x0A> "
        ));
        assert!(!super::udp_server_started(&UDP_SERVER[..UDP_SERVER.len() - 2]));
    }

    #[test]
    fn test_udp_read() {
        assert_eq!(
            super::udp_read(b"\x0D\x0Ahello\x0D\x0AOK\x0D\x0A> "),
            Ok(Some(&b"hello"[..]))
        );
        assert_eq!(super::udp_read(UDP_NO_DATA), Ok(None));
        assert_eq!(super::udp_read(b"\x0D\x0A\x0D\x0AOK\x0D\x0A> "), Ok(None));
        // The data can contain the end of a reply.
        let input = b"\x0D\x0Ax01x02\x0D\x0AOK\x0D\x0A> x03x04\x0D\x0AOK\x0D\x0A> ";
        assert_eq!(
            super::udp_read(input),
            Ok(Some(&b"x01x02\x0D\x0AOK\x0D\x0A> x03x04"[..]))
        );
    }

    #[test]
    fn test_udp_read_rejects_bad_replies() {
        let bad: [&[u8]; 5] = [
            b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ",
            b"OK\x0D\x0A",
            b"hello\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0Ahello\x0D\x0AOK\x0D\x0A>",
            b"",
        ];
        for reply in bad {
            assert_eq!(super::udp_read(reply), Err(()), "{reply:?}");
        }
    }

    #[test]
    fn mqtt_connected_accepts_only_the_mqtt_reply() {
        assert!(super::mqtt_connected(
            b"\x0D\x0A[MQTT   ] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> "
        ));
        let bad: [&[u8]; 5] = [
            b"\x0D\x0A[TCP  RC] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A[MQTT   ] Connecting to 192.168.100.102\x0D\x0AERROR\x0D\x0A> ",
            b"\x0D\x0A[MQTT   ] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A>",
            b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ",
            b"",
        ];
        for reply in bad {
            assert!(!super::mqtt_connected(reply), "{reply:?}");
        }
    }

    #[test]
    fn test_p_status_udp() {
        assert_eq!(super::p_status(P_UDP_IDLE), None);
        assert_eq!(super::p_status(P_UDP_CLIENT), None);
        let sender = super::p_status(P_UDP_READ).unwrap();
        assert_eq!(sender.to_string(), "192.168.100.102:50001");
    }

    #[test]
    fn test_command_ok_accepts_the_udp_server_stop_reply() {
        // The reply of P5=0 on a UDP server. `stop_server` checks it with `command_ok`.
        assert!(super::command_ok(
            b"\x0D\x0A[UDP TSK] Killed\x0D\x0AOK\x0D\x0A> "
        ));
    }

    #[test]
    fn test_command_ok() {
        assert!(super::command_ok(b"\r\n\r\nOK\r\n> "));
        assert!(super::command_ok(
            b"\r\n[TCP TSK] Multi-Accept Setup\r\n[TCP SVR] Waiting on connection ...\r\nOK\r\n> "
        ));
        assert!(!super::command_ok(b"\r\n-1\r\nERROR\r\n> "));
        assert!(!super::command_ok(b"\r\n\r\nOK"));
    }

    // The TLS replies were captured from a B-L475E-IOT01A board (firmware C3.5.2.7).
    const TLS_OPENED: &[u8] =
        b"\x0D\x0A[TCP SSL] Connecting to 192.168.100.102\x0D\x0AOK\x0D\x0A> ";
    const TLS_REJECTED: &[u8] = b"\x0D\x0A[TCP SSL] Connecting to 192.168.100.102\x0D\x0A[TCP SSL] Advanced context, failed to connect\x0D\x0AERROR\x0D\x0A> ";
    const TLS_NO_ID: &[u8] = b"\x0D\x0A[TCP SSL] Initialize Identity failed\x0D\x0A[TCP SSL] Advanced context, failed to connect\x0D\x0AERROR\x0D\x0A> ";
    const TLS_BAD_CA: &[u8] = b"[TCP SSL] Root CA certificate failed to initialize: 4\x0D\x0A[TCP SSL] Advanced context, failed to connect\x0D\x0AERROR\x0D\x0A> ";

    #[test]
    fn test_tls_connected() {
        let (_, response) = super::connect_response(TLS_OPENED).unwrap();
        assert!(matches!(response, super::ConnectResponse::Ok));
        // The TCP reply still works.
        let tcp = b"\x0D\x0A[TCP  RC] Connecting to 1.2.3.4:80\x0D\x0AOK\x0D\x0A> ";
        let (_, response) = super::connect_response(tcp).unwrap();
        assert!(matches!(response, super::ConnectResponse::Ok));
    }

    #[test]
    fn test_tls_connect_failures() {
        for reply in [TLS_REJECTED, TLS_NO_ID, TLS_BAD_CA] {
            let (_, response) = super::connect_response(reply).unwrap();
            assert!(
                matches!(response, super::ConnectResponse::Error),
                "{reply:?}"
            );
        }
        // No prompt: not a reply that the driver can trust.
        assert!(super::connect_response(&TLS_OPENED[..TLS_OPENED.len() - 2]).is_err());
    }
    #[test]
    fn test_response_parser_eagerness() {
        let payload = &[
            0x01, 0x02, 0x0d, 0x0a, 0x4f, 0x4b, 0x0d, 0x0a, 0x3e, 0x20, 0x03, 0x04,
        ];
        let input = &[
            0x0d, 0x0a, 0x01, 0x02, 0x0d, 0x0a, 0x4f, 0x4b, 0x0d, 0x0a, 0x3e, 0x20, 0x03, 0x04,
            0x0d, 0x0a, 0x4f, 0x4b, 0x0d, 0x0a, 0x3e, 0x20,
        ];
        let result = super::parse_response(input);
        assert!(result.is_ok());
        let (_, response) = result.unwrap();
        if let super::ReadResponse::Ok(data) = response {
            assert_eq!(data, payload);
        } else {
            assert!(false);
        }
    }

    #[test]
    fn test_response_parser_expected_error() {
        let input = &[
            0x0d, 0x0a, 0x2d, 0x31, 0x0d, 0x0a, 0x45, 0x52, 0x52, 0x4f, 0x52, 0x0d, 0x0a, 0x3e,
            0x20,
        ];
        let result = super::parse_response(input);
        assert!(result.is_ok());
        let (_, response) = result.unwrap();
        assert!(matches!(response, super::ReadResponse::Err));
    }

    #[test]
    fn parse_response_keeps_data_that_looks_like_an_error() {
        let input = b"\r\nab-1\r\nERROR\r\n> \r\nOK\r\n> ";

        let (_, response) = super::parse_response(input).unwrap();

        assert!(matches!(response, super::ReadResponse::Ok(b"ab-1\r\nERROR\r\n> ")));
    }

    #[test]
    fn test_response_parser_unexpected_error() {
        let input = &[
            0x0d, 0x0a, 0x2d, 0x31, 0x0d, 0x0a, 0x52, 0x0d, 0x0a, 0x3e, 0x20,
        ];
        let result = super::parse_response(input);
        assert!(result.is_err());
    }

    // Captured from a B-L475E-IOT01A board (firmware C3.5.2.7), joined. The SSIDs and the
    // BSSIDs are replaced.
    const F0_REPLY: &[u8] = b"\x0D\x0A\
#001,\"net-1\",02:00:00:00:00:01,-65,300.0,Infrastructure,WPA2 AES,2.4GHz,9\x0D\x0A\
#002,\"net-2\",02:00:00:00:00:02,-95,300.0,Infrastructure,WPA2 AES,2.4GHz,9\x0D\x0A\
#003,\"net 3\",02:00:00:00:00:03,-51,144.4,Infrastructure,WPA2 Mixed,2.4GHz,1\x0D\x0A\
#004,\"\",02:00:00:00:00:04,-78,144.4,Infrastructure,Open,2.4GHz,6\x0D\x0A\
#005,\"net-5\",02:00:00:00:00:05,-88,150.0,Infrastructure,WPA2 AES,2.4GHz,11\x0D\x0A\
OK\x0D\x0A> ";

    const F0_EMPTY: &[u8] = b"\x0D\x0AOK\x0D\x0A> ";

    /// A good `F0` reply with the given lines, and the prompt.
    fn f0_reply(lines: &[String]) -> Vec<u8> {
        let mut reply = b"\x0D\x0A".to_vec();
        for line in lines {
            reply.extend(line.as_bytes());
            reply.extend(b"\x0D\x0A");
        }
        reply.extend(b"OK\x0D\x0A> ");
        reply
    }

    /// A line of `F0` with the given SSID, RSSI, and channel.
    fn f0_line(ssid: &str, rssi: i16, channel: &str) -> String {
        format!(
            "#001,\"{ssid}\",02:00:00:00:00:01,{rssi},300.0,Infrastructure,WPA2 AES,2.4GHz,{channel}"
        )
    }

    #[test]
    fn test_f0_access_points() {
        let aps = super::f0_access_points(F0_REPLY, None).unwrap();
        assert_eq!(aps.len(), 5);
        assert_eq!(aps[0].ssid, "net-1");
        assert_eq!(aps[0].bssid, [2, 0, 0, 0, 0, 1]);
        assert_eq!(aps[0].rssi, -65);
        assert_eq!(aps[0].channel, 9);
        assert_eq!(aps[0].security, "WPA2 AES");
        assert_eq!(aps[2].ssid, "net 3");
        assert_eq!(aps[2].security, "WPA2 Mixed");
        // A hidden network has an empty SSID.
        assert_eq!(aps[3].ssid, "");
        assert_eq!(aps[3].security, "Open");
        assert_eq!(aps[4].ssid, "net-5");
        assert_eq!(aps[4].channel, 11);
    }

    #[test]
    fn test_f0_no_access_points() {
        assert!(super::f0_access_points(F0_EMPTY, None).unwrap().is_empty());
        let second_form = b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ";
        assert!(super::f0_access_points(second_form, None).unwrap().is_empty());
    }

    #[test]
    fn test_f0_ssid_with_comma_and_quote() {
        let reply = f0_reply(&[f0_line("a,b\"c", -60, "3")]);
        let aps = super::f0_access_points(&reply, None).unwrap();
        assert_eq!(aps[0].ssid, "a,b\"c");
        assert_eq!(aps[0].channel, 3);
    }

    #[test]
    fn test_f0_ssid_named_error() {
        let reply = f0_reply(&[f0_line("ERROR", -60, "3"), f0_line("TERROR-5G", -70, "4")]);
        let aps = super::f0_access_points(&reply, None).unwrap();
        assert_eq!(aps.len(), 2);
        assert_eq!(aps[0].ssid, "ERROR");
        assert_eq!(aps[1].ssid, "TERROR-5G");
    }

    #[test]
    fn test_f0_skips_a_bad_line() {
        let good = f0_line("good", -60, "3");
        let reply = f0_reply(&[
            f0_line("a", -60, "300"),
            f0_line("a", -60, "x"),
            f0_line("a", -60, "3").replace("-60", "abc"),
            f0_line("a", -60, "3").replace("02:00:00:00:00:01", "02:00:00:00:00"),
            f0_line(&"n".repeat(33), -60, "3"),
            // Seven fields: the band is missing.
            f0_line("a", -60, "3").replace(",2.4GHz", ""),
            "no hash".to_string(),
            good,
        ]);
        let aps = super::f0_access_points(&reply, None).unwrap();
        assert_eq!(aps.len(), 1);
        assert_eq!(aps[0].ssid, "good");
    }

    #[test]
    fn test_f0_rejects_bad_replies() {
        assert!(super::f0_access_points(b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> ", None).is_none());
        assert!(super::f0_access_points(&F0_REPLY[2..], None).is_none());
        assert!(super::f0_access_points(b"", None).is_none());
        assert!(super::f0_access_points(b"\x0D\x0Agarbage\x0D\x0AOK\x0D\x0A> ", None).is_none());
    }

    #[test]
    fn test_f0_cut_reply() {
        // Nine lines, and a tenth that is cut in the channel: `1` of `11`. No prompt.
        let lines: Vec<String> = (0..9).map(|_| f0_line("a", -60, "3")).collect();
        let mut reply = f0_reply(&lines);
        reply.truncate(reply.len() - b"OK\x0D\x0A> ".len());
        reply.extend(f0_line("cut", -60, "1").as_bytes());
        let aps = super::f0_access_points(&reply, None).unwrap();
        assert_eq!(aps.len(), 9);
        assert!(aps.iter().all(|ap| ap.ssid == "a"));
    }

    #[test]
    fn test_f0_keeps_the_strongest_10() {
        let lines: Vec<String> = (0..12)
            .map(|i| f0_line(&format!("net-{i}"), -90 + i, "3"))
            .collect();
        let aps = super::f0_access_points(&f0_reply(&lines), None).unwrap();
        assert_eq!(aps.len(), 10);
        // net-0 (-90) and net-1 (-89) are the weakest.
        let mut rssi: Vec<i16> = aps.iter().map(|ap| ap.rssi).collect();
        rssi.sort();
        assert_eq!(rssi, (-88..=-79).collect::<Vec<i16>>());
    }

    #[test]
    fn test_f0_keeps_a_strong_access_point_that_comes_last() {
        let mut lines: Vec<String> = (0..10).map(|i| f0_line("weak", -90 + i, "3")).collect();
        lines.push(f0_line("strong", -40, "3"));
        let aps = super::f0_access_points(&f0_reply(&lines), None).unwrap();
        assert_eq!(aps.len(), 10);
        assert!(aps.iter().any(|ap| ap.ssid == "strong"));
        assert!(!aps.iter().any(|ap| ap.rssi == -90));
    }

    // Captured from the same board. The address is the one of the test network.
    const T0_REPLY: &[u8] = b"\x0D\x0A192.168.100.102,15\x0D\x0AOK\x0D\x0A> ";
    const T0_DEAD: &[u8] = b"\x0D\x0A192.168.100.250,Timeout\x0D\x0AOK\x0D\x0A> ";
    const T0_NOT_CONNECTED: &[u8] = b"\x0D\x0A192.168.100.102,Not connected\x0D\x0AERROR\x0D\x0A> ";

    #[test]
    fn test_t0_ms() {
        assert_eq!(super::t0_ms(T0_REPLY), Ok(Some(15)));
        assert_eq!(
            super::t0_ms(b"\x0D\x0A10.0.0.1,0\x0D\x0AOK\x0D\x0A> "),
            Ok(Some(0))
        );
        assert_eq!(super::t0_ms(T0_DEAD), Ok(None));
    }

    #[test]
    fn test_t0_rejects_bad_replies() {
        let two = b"\x0D\x0A10.0.0.1,5\x0D\x0A10.0.0.1,6\x0D\x0AOK\x0D\x0A> ";
        for reply in [
            T0_NOT_CONNECTED,
            &b"\x0D\x0A-1\x0D\x0AERROR\x0D\x0A> "[..],
            two,
            b"\x0D\x0A10.0.0.1,-5\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A10.0.0.1,\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A10.0.0.1,99999999999\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0Anot-an-ip,5\x0D\x0AOK\x0D\x0A> ",
            b"\x0D\x0A\x0D\x0AOK\x0D\x0A> ",
            b"",
        ] {
            assert_eq!(super::t0_ms(reply), Err(()), "{reply:?}");
        }
    }
}
