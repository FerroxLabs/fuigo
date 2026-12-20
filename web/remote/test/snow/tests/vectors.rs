use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use sha2::{Digest, Sha256};
use snow::Builder;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

const ZERO: [u8; 8] = [0; 8];
const RELAY: &str = "wss://remote.murage.ai/v1/remote/ws";
const NOW: u64 = 1_800_000_000_000;

fn f(label: &str) -> [u8; 32] {
    Sha256::digest(format!("fuigo-remote/1/test/{label}")).into()
}

fn session(label: &str) -> [u8; 32] {
    let mut uuid: [u8; 16] = f(label)[..16].try_into().unwrap();
    uuid[6] = uuid[6] & 15 | 64;
    uuid[8] = uuid[8] & 63 | 128;
    let mut hex = String::new();
    for (i, b) in uuid.iter().enumerate() {
        if [4, 6, 8, 10].contains(&i) {
            hex.push('-');
        }
        write!(hex, "{b:02x}").unwrap();
    }
    Sha256::digest(hex.as_bytes()).into()
}

fn frame(kind: u8, from: &[u8], to: &[u8], body: &[&[u8]]) -> Vec<u8> {
    [&[&[kind], from, to][..], body].concat().concat()
}

fn fragment(id: u32, index: u16, final_chunk: bool, chunk: &[u8]) -> Vec<u8> {
    [
        id.to_be_bytes().as_slice(),
        &index.to_be_bytes(),
        &[u8::from(final_chunk)],
        chunk,
    ]
    .concat()
}

fn code(hash: &[u8]) -> [u8; 6] {
    let alphabet = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    std::array::from_fn(|i| {
        let n = (i * 5..i * 5 + 5).fold(0, |acc, bit| {
            (acc << 1) | ((hash[bit / 8] >> (7 - bit % 8)) & 1)
        });
        alphabet[usize::from(n)]
    })
}

#[test]
fn vectors() {
    let host = f("host");
    let phone = f("phone");
    let host_public = MontgomeryPoint::mul_base_clamped(host).to_bytes();
    let phone_public = MontgomeryPoint::mul_base_clamped(phone).to_bytes();
    let device: [u8; 32] = Sha256::digest(phone_public).into();
    let offer_id = &f("offer")[..16];
    let h = &f("host-e")[..8];
    let p = &f("phone-e")[..8];
    let psk = f("psk");
    let expiry = NOW / 1000 + 120;
    let offer = [
        &[1][..],
        offer_id,
        &psk,
        &expiry.to_be_bytes(),
        &host_public,
        h,
        &(RELAY.len() as u16).to_be_bytes(),
        RELAY.as_bytes(),
        b"\x04Desk",
    ]
    .concat();
    assert!(offer[1..17] == *offer_id && offer[17..49] == psk && offer[57..89] == host_public);
    let state = frame(
        1,
        &ZERO,
        h,
        &[&7_u64.to_be_bytes(), &[0, 1], &session("block")],
    );
    let lease = frame(
        7,
        &ZERO,
        h,
        &[
            &NOW.to_be_bytes(),
            &(NOW + 90_000).to_be_bytes(),
            &(NOW + 60_000).to_be_bytes(),
        ],
    );
    assert_eq!((state.len(), lease.len()), (59, 41));
    let mut output = BTreeMap::from([("offer", offer), ("state", state), ("lease", lease)]);
    let mut message = vec![0; 65_535];
    let mut plain = vec![0; 65_535];

    for valid in [true, false] {
        let prologue = [b"fuigo-remote/1".as_slice(), offer_id].concat();
        let pattern = "Noise_IKpsk2_25519_AESGCM_SHA256";
        let ik_p = f("ik-p");
        let ik_h = f("ik-h");
        let wrong = f("wrong");
        let mut initiator = Builder::new(pattern.parse().unwrap())
            .local_private_key(&phone)
            .unwrap()
            .remote_public_key(&host_public)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&ik_p)
            .prologue(&prologue)
            .unwrap()
            .psk(2, if valid { &psk } else { &wrong })
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = Builder::new(pattern.parse().unwrap())
            .local_private_key(&host)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&ik_h)
            .prologue(&prologue)
            .unwrap()
            .psk(2, &psk)
            .unwrap()
            .build_responder()
            .unwrap();
        let len = initiator.write_message(&[], &mut message).unwrap();
        let ik1 = frame(10, &ZERO, h, &[offer_id, &message[..len]]);
        assert_eq!(
            responder.read_message(&message[..len], &mut plain).unwrap(),
            0
        );
        let len = responder.write_message(&[], &mut message).unwrap();
        let ik2 = frame(11, h, p, &[offer_id, &message[..len]]);
        let response = initiator.read_message(&message[..len], &mut plain);
        if !valid {
            assert!(response.is_err());
            continue;
        }
        assert_eq!(response.unwrap(), 0);
        assert_eq!((ik1.len(), ik2.len()), (129, 81));
        let hash = initiator.get_handshake_hash().to_vec();
        assert!(hash == responder.get_handshake_hash());
        let greeting = fragment(0, 0, true, br#"{"op":"hello","device_name":"Phone"}"#);
        let paired = fragment(0, 0, true, br#"{"op":"paired"}"#);
        let mut initiator = initiator.into_transport_mode().unwrap();
        let mut responder = responder.into_transport_mode().unwrap();
        let n = initiator.write_message(&greeting, &mut message).unwrap();
        let hello = message[..n].to_vec();
        let read = responder.read_message(&hello, &mut plain).unwrap();
        assert!(plain[..read] == greeting);
        let n = responder.write_message(&paired, &mut message).unwrap();
        let paired = message[..n].to_vec();
        assert!(code(&hash).iter().all(u8::is_ascii_alphanumeric));
        output.extend([
            ("ik1", ik1),
            ("ik2", ik2),
            ("ikHash", hash),
            ("hello", hello),
            ("paired", paired),
            ("device", device[..16].to_vec()),
        ]);
    }

    for retry in [false, true] {
        let s = session("session");
        let retry_endpoint = f("retry-e");
        let from = if retry { &retry_endpoint[..8] } else { p };
        let kk_p = f(if retry { "retry-p" } else { "kk-p" });
        let kk_h = f(if retry { "retry-h" } else { "kk-h" });
        let pattern = "Noise_KK_25519_AESGCM_SHA256";
        let mut initiator = Builder::new(pattern.parse().unwrap())
            .local_private_key(&phone)
            .unwrap()
            .remote_public_key(&host_public)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&kk_p)
            .prologue(b"fuigo-remote/1")
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = Builder::new(pattern.parse().unwrap())
            .local_private_key(&host)
            .unwrap()
            .remote_public_key(&phone_public)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&kk_h)
            .prologue(b"fuigo-remote/1")
            .unwrap()
            .build_responder()
            .unwrap();

        let len = initiator.write_message(&[], &mut message).unwrap();
        let kk1 = frame(13, &ZERO, h, &[&device[..16], &message[..len]]);
        let forwarded = frame(13, from, h, &[&device[..16], &s, &message[..len]]);
        assert_eq!(
            responder.read_message(&message[..len], &mut plain).unwrap(),
            0
        );
        let len = responder.write_message(&[], &mut message).unwrap();
        let kk2 = frame(14, h, from, &[&message[..len]]);
        assert_eq!(
            initiator.read_message(&message[..len], &mut plain).unwrap(),
            0
        );
        assert_eq!((kk1.len(), forwarded.len(), kk2.len()), (81, 113, 65));

        let mut initiator = initiator.into_transport_mode().unwrap();
        let mut responder = responder.into_transport_mode().unwrap();
        let version = fragment(0, 0, true, br#"{"op":"version","v":1}"#);
        let len = initiator.write_message(&version, &mut message).unwrap();
        let v = message[..len].to_vec();
        assert!(responder.read_message(&v, &mut plain).is_ok());
        let len = responder.write_message(&version, &mut message).unwrap();
        let host_version = message[..len].to_vec();
        assert!(initiator.read_message(&host_version, &mut plain).is_ok());

        let msg = URL_SAFE_NO_PAD.encode(&f("msg")[..16]);
        let empty = format!(r#"{{"op":"prompt","session":"s","text":"","client_msg_id":"{msg}"}}"#);
        let prompt = empty.replacen(
            r#""text":"""#,
            &format!(r#""text":"{}""#, "x".repeat(61_441 - empty.len())),
            1,
        );
        assert_eq!(prompt.len(), 61_441);
        let mut chunks = Vec::new();
        for (index, part) in prompt.as_bytes().chunks(61_440).enumerate() {
            let input = fragment(1, index as u16, index == 1, part);
            let len = initiator.write_message(&input, &mut message).unwrap();
            assert_eq!(len + 17, [61_480, 41][index]);
            let ciphertext = message[..len].to_vec();
            if index == 0 {
                message[len - 1] ^= 1;
                assert!(responder.read_message(&message[..len], &mut plain).is_err());
            }
            let n = responder.read_message(&ciphertext, &mut plain).unwrap();
            assert!(plain[..n] == input);
            assert!(responder.read_message(&ciphertext, &mut plain).is_err());
            chunks.push(ciphertext);
        }
        let ack = fragment(
            1,
            0,
            true,
            format!(r#"{{"op":"ack","client_msg_id":"{msg}"}}"#).as_bytes(),
        );
        let len = responder.write_message(&ack, &mut message).unwrap();
        let actual = initiator.read_message(&message[..len], &mut plain).unwrap();
        assert!(plain[..actual] == ack);
        if !retry {
            output.extend([
                ("kk1", kk1),
                ("forwarded", forwarded),
                ("kk2", kk2),
                ("v", v),
                ("hostVersion", host_version),
                ("ack", message[..len].to_vec()),
                ("chunk1", chunks.remove(0)),
                ("chunk2", chunks.remove(0)),
            ]);
        } else {
            output.extend([
                ("retry1", kk1),
                ("retryForwarded", forwarded),
                ("retry2", kk2),
            ]);
        }
    }

    if let Some(path) = std::env::var_os("REMOTE_SNOW_VECTOR_FILE") {
        let fields = output
            .iter()
            .map(|(name, bytes)| format!(r#""{name}":"{}""#, URL_SAFE_NO_PAD.encode(bytes)))
            .collect::<Vec<_>>()
            .join(",");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        writeln!(file, "{{{fields}}}").unwrap();
    }
}
