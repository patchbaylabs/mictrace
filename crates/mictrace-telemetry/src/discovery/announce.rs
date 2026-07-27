//! Shure device-announce parsing (spec/04 §4.5.1, TODO X.14) — the pure,
//! I/O-free half of discovery.
//!
//! Protocol provenance: see this crate's `PROVENANCE.md` ("Shure device
//! announce (discovery)"). Implemented from a passive black-box capture on
//! our own hardware — no NDA material, no circumvention of any technical
//! protection measure, no code copied from anywhere.
//!
//! ## Wire shape
//!
//! Devices announce themselves *unprompted* on UDP multicast
//! [`ANNOUNCE_GROUP`]`:`[`ANNOUNCE_PORT`] every ~4 s. Each datagram is a
//! 20-byte ESTA/ACN-style header followed by an ASCII `(k=v),(k=v),…` body
//! and one NUL terminator:
//!
//! ```text
//! [3..5]   u16 be  total datagram length
//! [14..16] "en"    language tag
//! [18..20] u16 be  body length; body starts at 20, NUL at 20 + body_len
//! ```
//!
//! Those three offsets are the only structure [`parse_announce`] relies on,
//! and each is cross-checked against the datagram's own length — a packet
//! that isn't one of these announcements fails the length checks rather
//! than being misparsed into a plausible-looking device.
//!
//! ## The group is not Shure-only
//!
//! Other vendors' gear announces on the same group with the same framing —
//! our own capture caught a Yamaha console doing it (see the
//! `foreign_yamaha_console.bin` fixture). Classification therefore keys off
//! `acn-fctn` via [`classify`], never off "it arrived on the group", and
//! unrecognized functions are skipped rather than guessed at. Getting this
//! wrong invents a telemetry source for a mixing console.

use std::net::Ipv4Addr;
use std::time::Duration;

/// The multicast group Shure devices announce themselves on.
pub const ANNOUNCE_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 254, 253);

/// The UDP port [`ANNOUNCE_GROUP`] announcements arrive on.
pub const ANNOUNCE_PORT: u16 = 8427;

/// The longest announce interval observed on real hardware (receivers
/// ~4.10 s, chargers ~4.24 s). A listen window shorter than this can miss a
/// device that is present and healthy, so [`crate::discovery::listen`]'s
/// default window is a multiple of it.
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(4250);

/// Fixed size of the binary header preceding the `(k=v)` body.
const HEADER_LEN: usize = 20;

/// One parsed announcement. Only the keys mictrace actually consumes are
/// lifted out — the datagram carries others (`acn-services`,
/// `device-description`, …) that discovery has no use for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    /// The device's full `cid`, e.g.
    /// `DDA1C0DD-0000-11DD-A000-000EDDCCCCCC`.
    ///
    /// Note that most of this string is **not** device-unique: everything
    /// after the first 8 hex digits is a constant vendor-namespace suffix,
    /// byte-identical across every device we captured (including the
    /// non-Shure one). Use [`device_key`](Self::device_key) for identity.
    pub cid: String,
    /// The device-unique prefix of [`cid`](Self::cid) — its first 8 hex
    /// digits, which are octets 2..=5 of the announcing interface's MAC.
    ///
    /// This is the stable identity a discovered source's `source_id` is
    /// built from (spec/04 §4.5.1), so an operator's DHCP lease change
    /// can't orphan every binding in the show file. Caveat: it identifies a
    /// *network interface*, not a chassis — a ULX-D's Dante ports have
    /// their own MACs. Only the control interface announces, so this is
    /// well-defined in practice, but it's a property we observed rather
    /// than a documented guarantee.
    pub device_key: String,
    /// `acn-fctn` — the device function, e.g. `ULXD4_RX`. The input to
    /// [`classify`].
    pub fctn: String,
    /// `acn-uacn` — the user/model string, e.g. `ULXD4Q G50 REV3`. Display
    /// only; never parsed for channel count or family.
    pub uacn: String,
    /// The device's own self-reported address, from `csl-esta.dmp`. `None`
    /// if absent or unparseable, in which case the caller should fall back
    /// to the datagram's sender address.
    pub addr: Option<Ipv4Addr>,
}

/// What kind of device an `acn-fctn` denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    /// A wireless receiver, bindable to logical channels.
    ///
    /// `nominal_channels` is a **hint only**: it says what this device
    /// function normally has, and the confirm probe (TODO X.15) replaces it
    /// with the channel count the receiver itself reports. Never bind
    /// against this number — a ULXD4Q and a ULXD4D announce different
    /// functions but nothing guarantees that mapping holds for a family we
    /// haven't seen.
    Receiver { nominal_channels: u16 },
    /// A networked charger (e.g. SBRC). Worth adding as a source for
    /// battery health (M5.7), but has no RF channels to bind.
    Charger,
}

/// Maps an `acn-fctn` to what mictrace should do with the device, or `None`
/// for a function we don't recognize.
///
/// `None` is the correct answer for anything unknown, including gear from
/// other vendors sharing the group — see this module's own doc comment.
/// Axient Digital, SLX-D, and Sennheiser functions are not represented
/// here: no such device was present in the capture this was written from,
/// and inventing their strings would be a guess dressed up as support.
pub fn classify(fctn: &str) -> Option<DeviceClass> {
    match fctn {
        "ULXD4_RX" => Some(DeviceClass::Receiver {
            nominal_channels: 4,
        }),
        "ULXD2_RX" => Some(DeviceClass::Receiver {
            nominal_channels: 2,
        }),
        "CH_SBRC" => Some(DeviceClass::Charger),
        _ => None,
    }
}

/// Maps a device's self-reported `MODEL` (from the confirm probe) to what
/// mictrace should do with it, or `None` for a model we don't recognize.
///
/// [`classify`] is the primary path and stays authoritative wherever an
/// announcement exists. This is the fallback for a device found by the
/// active sweep, which never announced and therefore has no `acn-fctn` to
/// key off — without it every swept device is assumed to be a receiver,
/// which puts an eight-bay charger in the bindable list and lets its bays
/// claim the logical channels the real receivers should own.
///
/// `None` means "keep whatever the caller already assumed"; it is *not* a
/// negative answer. Only models we have a committed capture for appear
/// here, for the same reason [`classify`] lists only captured functions —
/// inventing SLX-D or Axient model strings would be a guess dressed up as
/// support.
pub fn classify_model(model: &str) -> Option<DeviceClass> {
    match model.trim() {
        "SBRC" => Some(DeviceClass::Charger),
        "ULXD4Q" => Some(DeviceClass::Receiver {
            nominal_channels: 4,
        }),
        "ULXD4D" => Some(DeviceClass::Receiver {
            nominal_channels: 2,
        }),
        _ => None,
    }
}

/// Parses one announce datagram, or returns `None` if `payload` isn't one.
///
/// Rejects rather than guesses: every header field is cross-checked against
/// the datagram's actual length, so an unrelated packet that happens to
/// land on the group is dropped instead of being coerced into an
/// [`Announce`] with garbage fields.
pub fn parse_announce(payload: &[u8]) -> Option<Announce> {
    // Header + body + the NUL terminator.
    if payload.len() < HEADER_LEN + 1 {
        return None;
    }
    if be_u16(payload, 3)? as usize != payload.len() {
        return None;
    }
    if &payload[14..16] != b"en" {
        return None;
    }
    let body_len = be_u16(payload, 18)? as usize;
    // Body must occupy exactly the rest of the datagram, less its NUL.
    if HEADER_LEN.checked_add(body_len)?.checked_add(1)? != payload.len() {
        return None;
    }
    if payload[HEADER_LEN + body_len] != 0 {
        return None;
    }

    // Lossy rather than strict: a device with an odd byte in its user-set
    // name should still be discoverable, and every field we actually key
    // off (`acn-fctn`, `cid`) is machine-generated ASCII.
    let body = String::from_utf8_lossy(&payload[HEADER_LEN..HEADER_LEN + body_len]);
    let pairs = parse_kv(&body);
    let get = |key: &str| {
        pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_string())
    };

    let cid = get("cid")?;
    let device_key = device_key_from_cid(&cid)?;
    Some(Announce {
        addr: get("csl-esta.dmp").as_deref().and_then(parse_dmp_addr),
        fctn: get("acn-fctn").unwrap_or_default(),
        uacn: get("acn-uacn").unwrap_or_default(),
        device_key,
        cid,
    })
}

/// The device-unique prefix of a `cid` — its first 8 hex digits. `None` if
/// the `cid` is too short or those digits aren't hex, which would mean this
/// isn't the identifier shape we think it is.
fn device_key_from_cid(cid: &str) -> Option<String> {
    let prefix: String = cid.chars().take(8).collect();
    if prefix.len() == 8 && prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(prefix.to_ascii_uppercase())
    } else {
        None
    }
}

/// Pulls the device address out of a `csl-esta.dmp` value, whose observed
/// shape is `esta.sdt/<ip>:<port>;esta.dmp/cd:<uuid>`.
fn parse_dmp_addr(value: &str) -> Option<Ipv4Addr> {
    let rest = value.strip_prefix("esta.sdt/")?;
    let host = rest.split([':', ';']).next()?;
    host.parse().ok()
}

/// Splits an ASCII `(k=v),(k=v),…` body into pairs, ignoring anything
/// malformed. No observed value contains a parenthesis, so scanning for the
/// next `)` is sufficient and needs no escaping rules.
fn parse_kv(body: &str) -> Vec<(&str, &str)> {
    let mut pairs = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(')') else { break };
        if let Some(eq) = after[..close].find('=') {
            pairs.push((&after[..eq], &after[eq + 1..close]));
        }
        rest = &after[close + 1..];
    }
    pairs
}

fn be_u16(buf: &[u8], at: usize) -> Option<u16> {
    let hi = *buf.get(at)? as u16;
    let lo = *buf.get(at + 1)? as u16;
    Some((hi << 8) | lo)
}

// ---------------------------------------------------------------------------
// Tests — driven by verbatim captures committed under `fixtures/discovery/`
// (see that directory's README for provenance and per-file roles).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const ULXD4Q: &[u8] = include_bytes!("../../fixtures/discovery/ulxd4q_receiver.bin");
    const ULXD4D: &[u8] = include_bytes!("../../fixtures/discovery/ulxd4d_receiver.bin");
    const SBRC: &[u8] = include_bytes!("../../fixtures/discovery/sbrc_charger.bin");
    const YAMAHA: &[u8] = include_bytes!("../../fixtures/discovery/foreign_yamaha_console.bin");

    const ALL_FIXTURES: [&[u8]; 4] = [ULXD4Q, ULXD4D, SBRC, YAMAHA];

    #[test]
    fn parses_a_four_channel_receiver() {
        let announce = parse_announce(ULXD4Q).expect("fixture parses");
        assert_eq!(announce.device_key, "DDA1C0DD");
        assert_eq!(announce.fctn, "ULXD4_RX");
        assert_eq!(announce.uacn, "ULXD4Q G50 REV3");
        assert_eq!(announce.addr, Some(Ipv4Addr::new(10, 249, 2, 39)));
        assert_eq!(
            classify(&announce.fctn),
            Some(DeviceClass::Receiver {
                nominal_channels: 4
            })
        );
    }

    #[test]
    fn parses_a_two_channel_receiver() {
        let announce = parse_announce(ULXD4D).expect("fixture parses");
        assert_eq!(announce.device_key, "DD46B4C3");
        assert_eq!(announce.uacn, "ULXD4D G50");
        assert_eq!(
            classify(&announce.fctn),
            Some(DeviceClass::Receiver {
                nominal_channels: 2
            })
        );
    }

    #[test]
    fn parses_a_charger_as_non_bindable() {
        let announce = parse_announce(SBRC).expect("fixture parses");
        assert_eq!(announce.device_key, "DD255B52");
        assert_eq!(classify(&announce.fctn), Some(DeviceClass::Charger));
    }

    /// The whole reason `classify` exists: the announce group is shared, and
    /// a console announcing on it must not become a telemetry source.
    #[test]
    fn a_foreign_device_on_the_group_parses_but_does_not_classify() {
        let announce = parse_announce(YAMAHA).expect("fixture parses");
        assert_eq!(announce.fctn, "Yamaha Console");
        assert_eq!(classify(&announce.fctn), None);
    }

    /// The sweep path has no `acn-fctn`, so the model is the only thing
    /// standing between an eight-bay charger and the bindable receiver list.
    #[test]
    fn a_charger_model_classifies_as_a_charger() {
        assert_eq!(classify_model("SBRC"), Some(DeviceClass::Charger));
        assert_eq!(
            classify_model("SBRC     "),
            Some(DeviceClass::Charger),
            "the wire pads MODEL to a fixed width"
        );
    }

    #[test]
    fn receiver_models_classify_as_receivers() {
        assert_eq!(
            classify_model("ULXD4Q"),
            Some(DeviceClass::Receiver {
                nominal_channels: 4
            })
        );
        assert_eq!(
            classify_model("ULXD4D"),
            Some(DeviceClass::Receiver {
                nominal_channels: 2
            })
        );
    }

    #[test]
    fn an_uncaptured_model_is_not_guessed_at() {
        for model in ["AD4Q", "SLXD4", "", "Yamaha Console"] {
            assert_eq!(classify_model(model), None, "{model} has no capture");
        }
    }

    /// The `cid` tail is a constant, so identity must come from the prefix.
    /// Guards against a future change keying off the full string.
    #[test]
    fn device_keys_are_unique_though_cid_suffixes_are_identical() {
        let announces: Vec<Announce> = ALL_FIXTURES
            .iter()
            .map(|f| parse_announce(f).expect("fixture parses"))
            .collect();

        let suffixes: Vec<&str> = announces.iter().map(|a| &a.cid[8..]).collect();
        assert!(
            suffixes.windows(2).all(|w| w[0] == w[1]),
            "expected a constant cid suffix across devices, got {suffixes:?}"
        );

        let mut keys: Vec<&str> = announces.iter().map(|a| a.device_key.as_str()).collect();
        keys.sort_unstable();
        let unique = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), unique, "device keys must be unique");
    }

    #[test]
    fn every_fixture_satisfies_the_documented_header_invariants() {
        for fixture in ALL_FIXTURES {
            assert_eq!(be_u16(fixture, 3).map(usize::from), Some(fixture.len()));
            assert_eq!(&fixture[14..16], b"en");
            let body_len = be_u16(fixture, 18).expect("body length") as usize;
            assert_eq!(HEADER_LEN + body_len + 1, fixture.len());
            assert_eq!(fixture[HEADER_LEN + body_len], 0);
        }
    }

    #[test]
    fn rejects_a_truncated_datagram() {
        for cut in 1..=8 {
            let short = &ULXD4Q[..ULXD4Q.len() - cut];
            assert_eq!(parse_announce(short), None, "cut {cut} should be rejected");
        }
    }

    #[test]
    fn rejects_a_datagram_whose_declared_length_disagrees() {
        let mut corrupt = ULXD4Q.to_vec();
        corrupt[4] = corrupt[4].wrapping_add(1);
        assert_eq!(parse_announce(&corrupt), None);
    }

    #[test]
    fn rejects_unrelated_traffic() {
        assert_eq!(parse_announce(b""), None);
        assert_eq!(parse_announce(b"hello"), None);
        assert_eq!(parse_announce(&[0u8; 64]), None);
    }

    #[test]
    fn parses_kv_pairs_and_skips_malformed_ones() {
        assert_eq!(
            parse_kv("(a=1),(b=2)"),
            vec![("a", "1"), ("b", "2")],
            "well-formed pairs"
        );
        assert_eq!(
            parse_kv("(no-equals),(b=2)"),
            vec![("b", "2")],
            "a pair without '=' is skipped, not fatal"
        );
        assert_eq!(parse_kv("(unterminated"), Vec::new());
        assert_eq!(
            parse_kv("(v=a=b)"),
            vec![("v", "a=b")],
            "only the first '=' separates"
        );
    }

    #[test]
    fn dmp_addr_survives_a_missing_or_odd_value() {
        assert_eq!(
            parse_dmp_addr("esta.sdt/10.0.0.5:57383;esta.dmp/cd:X"),
            Some(Ipv4Addr::new(10, 0, 0, 5))
        );
        assert_eq!(parse_dmp_addr("something-else"), None);
        assert_eq!(parse_dmp_addr("esta.sdt/not-an-ip:1"), None);
    }
}
