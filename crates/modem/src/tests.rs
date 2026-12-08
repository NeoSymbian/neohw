// SPDX-License-Identifier: Apache-2.0
use super::*;
use ::qrtr::wire::{self as qrtr, Header, PORT_CTRL};
use core::fmt;
use std::format;
const NODE: u32 = 1;

#[derive(Default)]
struct Fake {
    sent: Vec<Vec<u8>>,
    refuse: usize,
    logs: Vec<String>,
    bound: Vec<(u32, u32)>,
}

impl Bus for Fake {
    fn bind(&mut self, service: u32, port: u32) -> Result<(), i32> {
        self.bound.push((service, port));
        Ok(())
    }
    fn send(&mut self, port: u32, dst: (u32, u32), payload: &[u8], essential: bool) -> bool {
        if self.refuse > 0 {
            assert!(
                !essential,
                "essential retries are covered with the real router"
            );
            self.refuse -= 1;
            return false;
        }
        let h = Header {
            ty: qrtr::TYPE_DATA,
            src_node: NODE,
            src_port: port,
            dst_node: dst.0,
            dst_port: dst.1,
            ..Default::default()
        };
        self.sent.push(qrtr::encode(&h, payload));
        true
    }
    fn log(&mut self, args: fmt::Arguments) {
        self.logs.push(format!("{args}"));
    }
    fn utc_ms(&mut self) -> i64 {
        0
    }
}

fn fake() -> Fake {
    Fake::default()
}
fn modem() -> Cellular {
    let mut m = Cellular::new();
    m.state = State {
        radio_attached: true,
        radio_enabled: true,
        ..Default::default()
    };
    m
}
fn advance(m: &mut Cellular, f: &mut Fake, now: u64) {
    m.begin_tick(f, now);
    m.tick(f, now);
    m.poll(f, now);
}
impl Cellular {
    fn handle(&mut self, f: &mut Fake, packet: &[u8]) {
        let (h, payload) = qrtr::decode(packet).unwrap();
        let event = match h.ty {
            qrtr::TYPE_NEW_SERVER => {
                let (_, [service, instance, node, port]) = qrtr::ctrl_words(payload).unwrap();
                Event::ServerUp(Server {
                    service,
                    instance,
                    node,
                    port,
                })
            }
            qrtr::TYPE_DATA => Event::Packet {
                src: (h.src_node, h.src_port),
                dst_port: h.dst_port,
                payload: payload.to_vec(),
            },
            _ => panic!("unexpected cellular fixture"),
        };
        self.event(f, event);
    }
}
const HI_FROM: [u8; 6] = [0x73, 0x94, 0x21, 0x43, 0x65, 0xf7];
fn from_modem(ty: u32, src_port: u32, dst_port: u32, payload: &[u8]) -> Vec<u8> {
    let h = Header {
        ty,
        src_node: 0,
        src_port,
        dst_node: NODE,
        dst_port,
        ..Default::default()
    };
    qrtr::encode(&h, payload)
}

fn ns(service: u32, port: u32) -> Vec<u8> {
    from_modem(
        qrtr::TYPE_NEW_SERVER,
        PORT_CTRL,
        PORT_CTRL,
        &qrtr::ctrl(4, [service, 1, 0, port]),
    )
}

fn req(pkt: &[u8]) -> (u32, u32, u16, u16) {
    let (h, p) = qrtr::decode(pkt).unwrap();
    let m = qmi::Msg::parse(p).unwrap();
    (h.src_port, h.dst_port, m.id, m.txn)
}

fn ok(txn: u16, id: u16) -> qmi::Builder {
    qmi::Builder::new(qmi::RESPONSE, txn, id).result(0)
}

#[test]
fn nas_registration_name_and_bars() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(NAS, 51));
    let ids: Vec<_> = f.sent.iter().map(|s| req(s).2).collect();
    assert_eq!(
        ids,
        [
            nas::REGISTER_INDICATIONS,
            nas::GET_SERVING_SYSTEM,
            nas::GET_SIGNAL_INFO
        ]
    );
    let mut plmn = 283u16.to_le_bytes().to_vec();
    plmn.extend_from_slice(&10u16.to_le_bytes());
    plmn.push(0); // no description: ask for the name
    let ind = qmi::Builder::new(qmi::INDICATION, 1, nas::GET_SERVING_SYSTEM)
        .tlv(1, &[1, 1, 1, 2, 1, 8])
        .tlv(0x12, &plmn)
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 51, 0x22, &ind));
    assert_eq!(
        (m.status.reg, m.status.rat),
        (modem_ipc::reg::HOME, modem_ipc::rat::LTE)
    );
    // registered: voice-only (once), the network time (once), then the name
    let n = f.sent.len();
    let sel = &f.sent[n - 4];
    assert_eq!(req(sel).2, nas::SET_SYSTEM_SELECTION);
    let (_, pay) = qrtr::decode(sel).unwrap();
    let sel = qmi::Msg::parse(pay).unwrap();
    assert_eq!(
        (sel.tlv(0x11), sel.tlv(0x18), sel.tlv(0x17)),
        (Some(&[0x0c, 0][..]), Some(&[0u8; 4][..]), Some(&[0u8][..]))
    );
    assert_eq!(req(&f.sent[n - 3]).2, nas::GET_SYSTEM_SELECTION);
    assert_eq!(req(&f.sent[n - 2]).2, nas::GET_NETWORK_TIME);
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(id, nas::GET_PLMN_NAME);
    let mut t = alloc::vec![0, 0, 0, 0, 0, 4];
    t.extend_from_slice(b"Ucom");
    t.extend_from_slice(&[0, 0, 0, 7]);
    t.extend_from_slice(b"Ucom AM");
    let name = ok(txn, nas::GET_PLMN_NAME).tlv(0x10, &t).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 51, 0x22, &name));
    assert_eq!(m.status.operator.as_str(), "Ucom AM");
    let sig = qmi::Builder::new(qmi::INDICATION, 2, nas::SIGNAL_INFO_IND)
        .tlv(0x14, &[0xca, 0xee, 0xa3, 0xff, 0x24, 0x00])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 51, 0x22, &sig));
    assert_eq!(m.status.bars, 3);
    let n = f.sent.len();
    advance(&mut m, &mut f, 10_000);
    assert_eq!(f.sent.len(), n);
    advance(&mut m, &mut f, 40_000);
    assert_eq!(f.sent.len(), n + 2);
}

fn sent_tlv(f: &Fake, t: u8) -> Vec<u8> {
    let (_, pay) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    qmi::Msg::parse(pay).unwrap().tlv(t).unwrap().to_vec()
}

#[test]
fn caller_id_prefix() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    m.clir = modem_ipc::clir::HIDE;
    m.dial(&mut f, "+37400000012").unwrap();
    assert_eq!(sent_tlv(&f, 1), b"#31#+37400000012");
    assert_eq!(m.status.call.number.as_str(), "+37400000012");
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    m.clir = modem_ipc::clir::HIDE;
    m.dial(&mut f, "*31#+37400000012").unwrap();
    assert_eq!(sent_tlv(&f, 1), b"*31#+37400000012");
    assert_eq!(m.status.call.number.as_str(), "+37400000012");
}

#[test]
fn call_waiting_query_and_set() {
    use modem_ipc::waiting;
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    m.call_waiting(&mut f, waiting::QUERY).unwrap();
    assert_eq!(m.status.waiting, waiting::BUSY);
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(
        (id, sent_tlv(&f, 0x10)),
        (voice::GET_CALL_WAITING, alloc::vec![1])
    );
    let reply = ok(txn, id).u8(0x10, 0x01).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 50, 0x23, &reply));
    assert_eq!(m.status.waiting, waiting::ON);
    m.call_waiting(&mut f, waiting::DEACTIVATE).unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(
        (id, sent_tlv(&f, 1)),
        (voice::SET_SUPS_SERVICE, alloc::vec![2, 0x0f])
    );
    m.handle(
        &mut f,
        &from_modem(qrtr::TYPE_DATA, 50, 0x23, &ok(txn, id).finish()),
    );
    assert_eq!(m.status.waiting, waiting::OFF);
    m.call_waiting(&mut f, waiting::ACTIVATE).unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    let refused = qmi::Builder::new(qmi::RESPONSE, txn, id).result(3).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 50, 0x23, &refused));
    assert_eq!(m.status.waiting, waiting::ERROR);
    assert_eq!(m.call_waiting(&mut f, 9), Err(KERR_ARGUMENT));
}

#[test]
fn a_hangup_the_modem_never_gets_still_ends_the_call() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    assert_eq!(m.dial(&mut f, "+37400000012"), Ok(()));
    let (_, _, _, txn) = req(f.sent.last().unwrap());
    let dial_ok = ok(txn, voice::DIAL).u8(0x10, 1).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 50, 0x23, &dial_ok));
    advance(&mut m, &mut f, 1000);
    f.refuse = usize::MAX; // the modem takes nothing
    assert_eq!(m.hangup(&mut f), Ok(()));
    assert_eq!(m.status.call.state, call::DISCONNECTING);
    advance(&mut m, &mut f, 3000);
    assert_eq!(m.status.call.state, call::DISCONNECTING);
    advance(&mut m, &mut f, 8100); // 5 s after tick first saw it disconnecting
    assert_eq!(m.status.call.state, call::END);
    f.refuse = 0;
    assert_eq!(m.dial(&mut f, "+37400000012"), Ok(()));
}

#[test]
fn a_refused_end_is_sent_again() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    m.dial(&mut f, "+37400000012").unwrap();
    let (_, _, _, txn) = req(f.sent.last().unwrap());
    let dial_ok = ok(txn, voice::DIAL).u8(0x10, 1).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 50, 0x23, &dial_ok));
    f.refuse = 1;
    m.hangup(&mut f).unwrap();
    let n = f.sent.len();
    advance(&mut m, &mut f, 1500);
    assert_eq!(f.sent.len(), n + 1);
    assert_eq!(req(f.sent.last().unwrap()).2, voice::END);
    advance(&mut m, &mut f, 1600);
    assert_eq!(f.sent.len(), n + 1); // sent: no more retries
}

#[test]
fn a_dial_that_goes_nowhere_ends() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    m.dial(&mut f, "+37400000012").unwrap();
    advance(&mut m, &mut f, 100);
    advance(&mut m, &mut f, 20_000);
    assert_eq!(m.status.call.state, call::ORIGINATION);
    advance(&mut m, &mut f, 31_000);
    assert_eq!(m.status.call.state, call::END);
    assert!(f.logs.iter().any(|l| l.contains("ended here")));
}

#[test]
fn keypad_tones_only_in_a_connected_call() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 50));
    assert_eq!(m.dtmf(&mut f, Some(b'5')), Err(KERR_NOT_READY));
    let conversation = qmi::Builder::new(qmi::INDICATION, 1, voice::ALL_CALL_STATUS_IND)
        .tlv(1, &[1, 3, 3, 0, 2, 3, 0, 0])
        .finish();
    m.handle(
        &mut f,
        &from_modem(qrtr::TYPE_DATA, 50, 0x23, &conversation),
    );
    assert_eq!(m.status.call.state, call::CONVERSATION);
    assert_eq!(m.dtmf(&mut f, Some(b'x')), Err(KERR_ARGUMENT));
    assert_eq!(m.dtmf(&mut f, Some(b'#')), Ok(()));
    let (_, pay) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    let q = qmi::Msg::parse(pay).unwrap();
    assert_eq!(
        (q.id, q.tlv(1)),
        (voice::START_CONT_DTMF, Some(&[3u8, b'#'][..]))
    );
    assert_eq!(m.dtmf(&mut f, None), Ok(()));
    let (_, pay) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    let q = qmi::Msg::parse(pay).unwrap();
    assert_eq!((q.id, q.tlv(1)), (voice::STOP_CONT_DTMF, Some(&[3u8][..])));
}

fn call_ind(calls: &[u8]) -> Vec<u8> {
    from_modem(
        qrtr::TYPE_DATA,
        77,
        0x23,
        &qmi::Builder::new(qmi::INDICATION, 1, voice::ALL_CALL_STATUS_IND)
            .tlv(1, calls)
            .finish(),
    )
}

#[test]
fn complete_call_list_survives_reorder_and_end_of_one_call() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(
        &mut f,
        &call_ind(&[2, 1, 3, 0, 1, 3, 0, 0, 2, 7, 0, 2, 3, 0, 0]),
    );
    assert_eq!(m.status.calls.len, 2);
    assert_eq!(m.status.call.id, 2);
    m.handle(
        &mut f,
        &call_ind(&[2, 2, 7, 0, 2, 3, 0, 0, 1, 3, 0, 1, 3, 0, 0]),
    );
    assert_eq!(m.status.calls.find(1).unwrap().state, call::CONVERSATION);
    m.handle(
        &mut f,
        &call_ind(&[2, 2, 9, 0, 2, 3, 0, 0, 1, 3, 0, 1, 3, 0, 0]),
    );
    assert_eq!(m.status.call.id, 1);
    assert_eq!(m.status.missed, 1);
    m.handle(
        &mut f,
        &call_ind(&[2, 2, 9, 0, 2, 3, 0, 0, 1, 3, 0, 1, 3, 0, 0]),
    );
    assert_eq!(m.status.missed, 1);
}

#[test]
fn reject_is_busy_with_end_fallback() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(&mut f, &call_ind(&[1, 1, 2, 0, 2, 3, 0, 0])); // call 1 incoming
    m.end_call(&mut f, 1).unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!((id, sent_tlv(&f, 1)), (voice::MANAGE_CALLS, alloc::vec![1]));
    let refused = qmi::Builder::new(qmi::RESPONSE, txn, id).result(3).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 77, 0x23, &refused));
    assert_eq!(req(f.sent.last().unwrap()).2, voice::END);
    assert_eq!(sent_tlv(&f, 1), alloc::vec![1]);
    m.handle(&mut f, &call_ind(&[1, 1, 9, 0, 2, 3, 0, 0]));
    assert_eq!(m.log.entries[0].kind, modem_ipc::log::REJECTED);
    assert_eq!(m.status.missed, 0);
    // accepted: no END afterwards
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(&mut f, &call_ind(&[1, 1, 2, 0, 2, 3, 0, 0]));
    m.end_call(&mut f, 1).unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    let n = f.sent.len();
    m.handle(
        &mut f,
        &from_modem(qrtr::TYPE_DATA, 77, 0x23, &ok(txn, id).finish()),
    );
    assert_eq!(f.sent.len(), n);
}

fn call_ind_numbered(calls: &[u8], numbers: &[(u8, u8, &str)]) -> Vec<u8> {
    let mut r = alloc::vec![numbers.len() as u8];
    for (id, pres, n) in numbers {
        r.extend_from_slice(&[*id, *pres, n.len() as u8]);
        r.extend_from_slice(n.as_bytes());
    }
    from_modem(
        qrtr::TYPE_DATA,
        77,
        0x23,
        &qmi::Builder::new(qmi::INDICATION, 1, voice::ALL_CALL_STATUS_IND)
            .tlv(1, calls)
            .tlv(0x10, &r)
            .finish(),
    )
}

#[test]
fn private_stays_private_since_and_multiparty() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.now = 4_000;
    m.handle(
        &mut f,
        &call_ind_numbered(&[1, 1, 2, 0, 2, 3, 0, 0], &[(1, 1, "")]),
    );
    let c = *m.status.calls.find(1).unwrap();
    assert_eq!((c.presentation, c.since), (1, 0));
    m.now = 9_000;
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 2, 3, 0, 0]));
    let c = *m.status.calls.find(1).unwrap();
    assert_eq!(
        (c.state, c.presentation, c.since),
        (call::CONVERSATION, 1, 9_000)
    );
    m.now = 20_000;
    // a second call joins: both multiparty; call 1 keeps its connect time
    m.handle(
        &mut f,
        &call_ind(&[2, 1, 3, 0, 2, 3, 1, 0, 2, 3, 0, 1, 3, 1, 0]),
    );
    let (a, b) = (
        *m.status.calls.find(1).unwrap(),
        *m.status.calls.find(2).unwrap(),
    );
    assert_eq!((a.since, a.multiparty, a.presentation), (9_000, true, 1));
    assert_eq!((b.since, b.multiparty), (20_000, true));
}

#[test]
fn blocked_call_is_rejected_before_it_rings() {
    use phone_rules::block::{Rule, why};
    let (mut m, mut f) = (modem(), fake());
    m.block.rules.push(Rule {
        prefix: true,
        calls: true,
        messages: false,
        number: String::from("+1900"),
    });
    m.handle(&mut f, &ns(VOICE, 77));
    // setup without a number: nothing decided yet, nothing sent
    let n = f.sent.len();
    m.handle(&mut f, &call_ind(&[1, 1, 10, 0, 2, 3, 0, 0]));
    assert_eq!(f.sent.len(), n);
    m.handle(
        &mut f,
        &call_ind_numbered(&[1, 1, 2, 0, 2, 3, 0, 0], &[(1, 0, "+19005550101")]),
    );
    let (_, _, id, _) = req(f.sent.last().unwrap());
    assert_eq!((id, sent_tlv(&f, 1)), (voice::MANAGE_CALLS, alloc::vec![1]));
    assert_eq!(m.status.calls.len, 0, "clients never see a blocked call");
    assert_eq!(m.status.call.state, call::END);
    m.handle(
        &mut f,
        &call_ind_numbered(&[1, 1, 9, 0, 2, 3, 0, 0], &[(1, 0, "+19005550101")]),
    );
    let e = m.log.entries[0];
    assert_eq!((e.kind, e.why), (modem_ipc::log::BLOCKED, why::PREFIX));
    assert_eq!(m.status.missed, 0);
    // another number rings normally
    m.handle(
        &mut f,
        &call_ind_numbered(&[1, 2, 2, 0, 2, 3, 0, 0], &[(2, 0, "+37491000000")]),
    );
    assert_eq!(
        (m.status.calls.len, m.status.call.state),
        (1, call::INCOMING)
    );
}

#[test]
fn private_callers_blocked_by_switch() {
    let (mut m, mut f) = (modem(), fake());
    m.block.private = true;
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(
        &mut f,
        &call_ind_numbered(&[1, 1, 2, 0, 2, 3, 0, 0], &[(1, 1, "")]),
    );
    assert_eq!(m.status.calls.len, 0);
    assert_eq!(req(f.sent.last().unwrap()).2, voice::MANAGE_CALLS);
}

#[test]
fn end_and_answer_releases_active_for_waiting() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(
        &mut f,
        &call_ind(&[2, 1, 3, 0, 1, 3, 0, 0, 2, 7, 0, 2, 3, 0, 0]),
    );
    m.manage(&mut f, modem_ipc::manage::END_ANSWER, 0).unwrap();
    let (_, _, id, _) = req(f.sent.last().unwrap());
    assert_eq!((id, sent_tlv(&f, 1)), (voice::MANAGE_CALLS, alloc::vec![2]));
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 1, 3, 0, 0]));
    assert_eq!(
        m.manage(&mut f, modem_ipc::manage::END_ANSWER, 0),
        Err(KERR_NOT_READY)
    );
}

fn nas_reads(f: &Fake) -> usize {
    f.sent
        .iter()
        .filter(|packet| {
            let (h, payload) = qrtr::decode(packet).unwrap();
            h.src_port == 0x22
                && qmi::Msg::parse(payload).is_some_and(|m| m.id == nas::GET_SERVING_SYSTEM)
        })
        .count()
}

#[test]
fn final_end_observes_actual_lte_once_per_second_without_radio_changes() {
    let (mut m, mut f) = (modem(), fake());
    m.state.ipa_up = true;
    m.time_asked = true; // only the serving-system reads are counted below
    m.handle(&mut f, &ns(NAS, 51));
    m.handle(&mut f, &ns(VOICE, 77));
    advance(&mut m, &mut f, 1000);
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 1, 3, 0, 0]));
    advance(&mut m, &mut f, 2000);
    m.handle(&mut f, &call_ind(&[1, 1, 9, 0, 1, 3, 0, 0]));
    f.sent.clear();
    advance(&mut m, &mut f, 2000);
    advance(&mut m, &mut f, 2999);
    assert_eq!(nas_reads(&f), 1);
    advance(&mut m, &mut f, 3000);
    assert_eq!(nas_reads(&f), 2);
    let lte = qmi::Builder::new(qmi::INDICATION, 1, nas::GET_SERVING_SYSTEM)
        .tlv(1, &[1, 1, 1, 2, 1, 8])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 51, 0x22, &lte));
    assert!(m.post_call.is_none());
    advance(&mut m, &mut f, 4000);
    assert_eq!(nas_reads(&f), 2);
    assert!(
        f.sent
            .iter()
            .all(|packet| req(packet).2 == nas::GET_SERVING_SYSTEM)
    );
    assert_eq!(m.status.generation, 0);
    assert!(
        f.logs
            .iter()
            .any(|line| line.contains("LTE confirmed after 1000ms"))
    );
}

#[test]
fn post_call_queries_are_bounded_and_end_of_one_call_does_not_arm_them() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(NAS, 51));
    m.handle(&mut f, &ns(VOICE, 77));
    advance(&mut m, &mut f, 1000);
    m.handle(
        &mut f,
        &call_ind(&[2, 1, 3, 0, 1, 3, 0, 0, 2, 7, 0, 2, 3, 0, 0]),
    );
    m.handle(
        &mut f,
        &call_ind(&[2, 1, 9, 0, 1, 3, 0, 0, 2, 7, 0, 2, 3, 0, 0]),
    );
    assert!(m.post_call.is_none());
    advance(&mut m, &mut f, 2000);
    m.handle(&mut f, &call_ind(&[0]));
    assert!(m.post_call.is_some());
    f.sent.clear();
    for now in (2000..=32_000).step_by(1000) {
        advance(&mut m, &mut f, now);
    }
    assert_eq!(nas_reads(&f), 30);
    assert!(m.post_call.is_none());
    assert!(f.sent.iter().all(|packet| matches!(
        req(packet).2,
        nas::GET_SERVING_SYSTEM | nas::GET_SIGNAL_INFO
    )));
    m.handle(&mut f, &call_ind(&[1, 3, 3, 0, 1, 3, 0, 0]));
    m.handle(&mut f, &call_ind(&[0]));
    assert!(m.post_call.is_some());
    m.handle(&mut f, &call_ind(&[1, 4, 2, 0, 2, 3, 0, 0]));
    assert!(m.post_call.is_none());
}

#[test]
fn routine_poll_does_not_insert_an_off_cadence_post_call_query() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(NAS, 51));
    m.handle(&mut f, &ns(VOICE, 77));
    advance(&mut m, &mut f, 29_500);
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 1, 3, 0, 0]));
    m.handle(&mut f, &call_ind(&[0]));
    f.sent.clear();
    advance(&mut m, &mut f, 29_500);
    assert_eq!(nas_reads(&f), 1);
    advance(&mut m, &mut f, 30_000); // the routine 30s poll is due halfway between post-call queries
    advance(&mut m, &mut f, 30_499);
    assert_eq!(nas_reads(&f), 1);
    advance(&mut m, &mut f, 30_500);
    assert_eq!(nas_reads(&f), 2);
}

#[test]
fn airplane_cancels_post_call_observation() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 1, 3, 0, 0]));
    m.handle(&mut f, &call_ind(&[0]));
    assert!(m.post_call.is_some());
    let _ = m.airplane(&mut f, true);
    assert!(m.post_call.is_none());
}

#[test]
fn manage_error_and_timeout_do_not_change_modem_reported_state() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.handle(&mut f, &call_ind(&[1, 1, 3, 0, 1, 3, 0, 0]));
    m.manage(&mut f, modem_ipc::manage::HOLD, 1).unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(id, voice::MANAGE_CALLS);
    assert!(m.status.pending);
    assert_eq!(m.status.call.state, call::CONVERSATION);
    let failure = qmi::Builder::new(qmi::RESPONSE, txn, id).result(3).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 77, 0x23, &failure));
    assert!(!m.status.pending);
    assert_eq!(m.status.result, -1003);
    assert_eq!(m.status.call.state, call::CONVERSATION);
    m.manage(&mut f, modem_ipc::manage::HOLD, 1).unwrap();
    advance(&mut m, &mut f, 15_000);
    assert!(!m.status.pending);
    assert_eq!(m.status.result, -33);
}

#[test]
fn airplane_confirmation_never_claims_online_and_survives_sim_events() {
    let (mut m, mut f) = (modem(), fake());
    m.status.airplane = true;
    m.handle(&mut f, &ns(DMS, 68));
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(id, DMS_SET_OPERATING_MODE);
    let (_, payload) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    assert_eq!(qmi::Msg::parse(payload).unwrap().tlv(1), Some(&[1][..]));
    m.handle(
        &mut f,
        &from_modem(qrtr::TYPE_DATA, 68, 0x20, &ok(txn, id).finish()),
    );
    assert!(!m.status.radio_online);
    assert!(!m.status.pending);
    m.handle(&mut f, &ns(UIM, 55));
    let c = qmi::Builder::new(qmi::INDICATION, 1, uim::STATUS_IND)
        .tlv(0x10, &[0, 0, 0, 0, 0, 0, 0, 0, 1, 1])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 55, 0x21, &c));
    advance(&mut m, &mut f, 5000);
    assert!(!m.status.radio_online && m.status.airplane);
    m.event(
        &mut fake(),
        Event::Reset {
            subsystem: hub_ipc::Subsystem::Mss,
            generation: m.status.generation.wrapping_add(1),
        },
    );
    assert!(m.status.airplane);
}

#[test]
fn rejected_pin_updates_attempts_and_is_never_retried() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(UIM, 55));
    m.status.sim = modem_ipc::sim::PIN_REQUIRED;
    assert_eq!(m.verify_pin(&mut f, b"123"), Err(KERR_ARGUMENT));
    m.verify_pin(&mut f, b"1234").unwrap();
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(id, uim::VERIFY_PIN);
    let (_, payload) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    assert_eq!(qmi::Msg::parse(payload).unwrap().tlv(1), Some(&[6, 0][..]));
    let rejected = qmi::Builder::new(qmi::RESPONSE, txn, id)
        .result(12)
        .tlv(0x10, &[0, 10])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 55, 0x21, &rejected));
    assert_eq!(m.status.sim, modem_ipc::sim::BLOCKED);
    assert_eq!(m.status.pin_attempts, 0);
    let count = f
        .sent
        .iter()
        .filter(|p| req(p).2 == uim::VERIFY_PIN)
        .count();
    advance(&mut m, &mut f, 60_000);
    assert_eq!(
        f.sent
            .iter()
            .filter(|p| qmi::Msg::parse(qrtr::decode(p).unwrap().1)
                .is_some_and(|q| q.id == uim::VERIFY_PIN))
            .count(),
        count
    );
    assert_eq!(m.verify_pin(&mut f, b"1234"), Err(KERR_NOT_READY));
}

#[test]
fn cancel_before_delayed_dial_response_sends_end_with_assigned_id() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.dial(&mut f, "+37400000001").unwrap();
    let (_, _, _, txn) = req(f.sent.last().unwrap());
    assert_eq!(m.status.call.id, 0);
    assert!(m.status.pending);
    assert_eq!(m.end_call(&mut f, 0), Ok(()));
    assert!(m.hangup_pending);
    let response = ok(txn, voice::DIAL).u8(0x10, 7).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 77, 0x23, &response));
    let (_, _, id, _) = req(f.sent.last().unwrap());
    assert_eq!(id, voice::END);
    let (_, p) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    assert_eq!(qmi::Msg::parse(p).unwrap().tlv(1), Some(&[7][..]));
    assert_eq!(m.status.call.state, call::DISCONNECTING);
}

#[test]
fn watchdog_detects_three_lost_poll_cycles_but_not_airplane_idle() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(NAS, 70));
    advance(&mut m, &mut f, 1);
    assert!(!m.watchdog());
    advance(&mut m, &mut f, 90_002);
    assert!(m.watchdog());
    m.status.airplane = true;
    assert!(!m.watchdog());
}

#[test]
fn cancel_after_dial_indication_before_response_sends_end() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(VOICE, 77));
    m.dial(&mut f, "+37400000001").unwrap();
    m.handle(&mut f, &call_ind(&[1, 7, 1, 0, 1, 3, 0, 0]));
    assert!(m.status.pending);
    assert_eq!(m.status.call.id, 7);
    assert_eq!(m.end_call(&mut f, 7), Ok(()));
    assert_eq!(req(f.sent.last().unwrap()).2, voice::END);
}

fn port_of(f: &Fake, their_port: u32) -> u32 {
    f.sent
        .iter()
        .map(|p| req(p))
        .find(|r| r.1 == their_port)
        .unwrap()
        .0
}

#[test]
fn refused_online_is_asked_three_times_then_registration_means_online() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(DMS, 68));
    let dms = port_of(&f, 68);
    m.status.sim = modem_ipc::sim::PRESENT;
    let mut asked = 0;
    for i in 0..10u64 {
        f.sent.clear();
        advance(&mut m, &mut f, 1 + i * 2500);
        let mode: Vec<_> = f
            .sent
            .iter()
            .map(|p| req(p))
            .filter(|r| r.2 == DMS_SET_OPERATING_MODE)
            .collect();
        for (_, _, id, txn) in mode {
            asked += 1;
            // "invalid transition": the modem is already online (C5)
            let refused = qmi::Builder::new(qmi::RESPONSE, txn, id).result(3).finish();
            m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 68, dms, &refused));
        }
    }
    assert_eq!(
        asked, RADIO_REFUSALS as usize,
        "bounded, not a resend every 2 s"
    );
    assert!(!m.status.pending);
    // NAS says registered: the radio is online whatever Set Operating Mode said
    m.handle(&mut f, &ns(NAS, 51));
    let nas_port = port_of(&f, 51);
    let home = qmi::Builder::new(qmi::INDICATION, 1, nas::GET_SERVING_SYSTEM)
        .tlv(1, &[1, 1, 1, 2, 1, 8])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 51, nas_port, &home));
    assert!(m.status.radio_online);
    // a new intent may be asked for again
    f.sent.clear();
    m.airplane(&mut f, true).unwrap();
    assert!(f.sent.iter().any(|p| req(p).2 == DMS_SET_OPERATING_MODE));
}

#[test]
fn airplane_intent_is_always_recorded() {
    // no SIM and no DMS client yet: the intent still holds (the caller saves it), the radio follows later
    let (mut m, mut f) = (modem(), fake());
    assert_eq!(m.airplane(&mut f, true), Ok(()));
    assert!(m.status.airplane);
    assert_eq!(m.airplane(&mut f, false), Ok(()));
    assert!(!m.status.airplane);
}

#[test]
fn pin_attempts_unknown_until_uim_reports() {
    let mut m = modem();
    assert_eq!(m.status.pin_attempts, 255);
    m.status.pin_attempts = 2;
    m.event(
        &mut fake(),
        Event::Reset {
            subsystem: hub_ipc::Subsystem::Mss,
            generation: m.status.generation.wrapping_add(1),
        },
    );
    assert_eq!(m.status.pin_attempts, 255);
    assert_eq!(Cellular::new().status.pin_attempts, 255);
}

fn deliver_hi(from_digits: &[u8], toa: u8, ndigits: u8) -> Vec<u8> {
    let mut p = alloc::vec![0x04, ndigits, toa];
    p.extend_from_slice(from_digits);
    p.extend_from_slice(&[
        0x00, 0x00, 0x62, 0x11, 0x51, 0x01, 0x50, 0x00, 0x61, 2, 0xC8, 0x34,
    ]);
    p
}

fn transfer(txn: u32, tpdu: &[u8]) -> Vec<u8> {
    let mut t = alloc::vec![0];
    t.extend_from_slice(&txn.to_le_bytes());
    t.push(6);
    t.extend_from_slice(&(tpdu.len() as u16).to_le_bytes());
    t.extend_from_slice(tpdu);
    from_modem(
        qrtr::TYPE_DATA,
        88,
        0x27,
        &qmi::Builder::new(qmi::INDICATION, 9, wms::EVENT_REPORT_IND)
            .tlv(0x11, &t)
            .finish(),
    )
}

#[test]
fn wms_comes_up_and_drains_storage() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(WMS, 88));
    let ids: Vec<u16> = f.sent.iter().map(|p| req(p).2).collect();
    assert_eq!(
        ids,
        [
            wms::SET_EVENT_REPORT,
            wms::SET_ROUTES,
            wms::GET_SMSC,
            wms::LIST_MESSAGES,
            wms::LIST_MESSAGES,
            wms::LIST_MESSAGES,
            wms::LIST_MESSAGES
        ]
    );
    // the first list (UIM, not read) has index 3: it is read, saved, then deleted
    let (_, _, _, txn) = req(&f.sent[3]);
    let list = ok(txn, wms::LIST_MESSAGES)
        .tlv(1, &[1, 0, 0, 0, 3, 0, 0, 0, 1])
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &list));
    let (_, _, id, txn) = req(f.sent.last().unwrap());
    assert_eq!(
        (id, sent_tlv(&f, 1)),
        (wms::RAW_READ, alloc::vec![0, 3, 0, 0, 0])
    );
    let tpdu = deliver_hi(&HI_FROM, 0x91, 11);
    let mut raw = alloc::vec![1, 6];
    raw.extend_from_slice(&(tpdu.len() as u16 + 1).to_le_bytes());
    raw.push(0); // stored messages may carry the SMSC address
    raw.extend_from_slice(&tpdu);
    let read = ok(txn, wms::RAW_READ).tlv(1, &raw).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &read));
    assert_eq!(m.status.sms_unread, 1);
    assert_ne!(
        req(f.sent.last().unwrap()).2,
        wms::DELETE,
        "not before the store is saved"
    );
    m.sms_saved(&mut f);
    assert_eq!(req(f.sent.last().unwrap()).2, wms::DELETE);
}

#[test]
fn smsc_and_storage_asked_again_once_registered() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(WMS, 88));
    let (_, _, _, txn) = req(&f.sent[2]);
    let refused = qmi::Builder::new(qmi::RESPONSE, txn, wms::GET_SMSC)
        .result(52)
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &refused));
    let n = f.sent.len();
    advance(&mut m, &mut f, 20_000);
    assert!(
        f.sent[n..].iter().all(|p| req(p).2 != wms::GET_SMSC),
        "not before registration"
    );
    m.status.reg = modem_ipc::reg::HOME;
    advance(&mut m, &mut f, 21_000);
    let at = n + f.sent[n..]
        .iter()
        .position(|p| req(p).2 == wms::GET_SMSC)
        .expect("asked again");
    let (_, _, _, txn) = req(&f.sent[at]);
    let mut t = b"145".to_vec();
    t.push(4);
    t.extend_from_slice(b"+374");
    let answer = ok(txn, wms::GET_SMSC).tlv(1, &t).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &answer));
    assert_eq!(m.sms.settings.smsc.as_str(), "+374");
    let n = f.sent.len();
    advance(&mut m, &mut f, 60_000);
    assert!(
        f.sent[n..].iter().all(|p| req(p).2 != wms::GET_SMSC),
        "not again once it worked"
    );
}

#[test]
fn incoming_message_is_acked_only_after_saving() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(WMS, 88));
    let before = m.status.sms_revision;
    m.handle(&mut f, &transfer(5, &deliver_hi(&HI_FROM, 0x91, 11)));
    assert!(m.sms.dirty && m.sms.alert);
    assert_ne!(m.status.sms_revision, before);
    assert_eq!((m.status.sms_unread, m.status.sms_senders), (1, 1));
    let msg = m.sms.messages.last().unwrap();
    assert_eq!(
        (msg.entry.number.as_str(), msg.text.as_str()),
        ("+37491234567", "Hi")
    );
    assert_ne!(req(f.sent.last().unwrap()).2, wms::SEND_ACK);
    m.sms_saved(&mut f);
    assert_eq!(req(f.sent.last().unwrap()).2, wms::SEND_ACK);
    assert_eq!(sent_tlv(&f, 1), wms::ack(5));
}

#[test]
fn blocked_sender_is_kept_without_alert() {
    use phone_rules::block::Rule;
    let (mut m, mut f) = (modem(), fake());
    m.block.rules.push(Rule {
        prefix: true,
        calls: false,
        messages: true,
        number: String::from("+374 91"),
    });
    m.handle(&mut f, &ns(WMS, 88));
    m.handle(&mut f, &transfer(6, &deliver_hi(&HI_FROM, 0x91, 11)));
    assert!(!m.sms.alert);
    assert_eq!(m.status.sms_unread, 0);
    assert_eq!(m.sms.messages[0].entry.state, modem_ipc::sms::BLOCKED);
    m.sms_saved(&mut f);
    assert_eq!(
        req(f.sent.last().unwrap()).2,
        wms::SEND_ACK,
        "the network still gets its ack"
    );
}

#[test]
fn send_then_delivery_report() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(WMS, 88));
    let id = m.sms_send(&mut f, "+37491234567", "Hi").unwrap();
    let (_, _, msg, txn) = req(f.sent.last().unwrap());
    assert_eq!(msg, wms::RAW_SEND);
    let raw = sent_tlv(&f, 1);
    assert_eq!(
        &raw[..4],
        &[6, raw.len() as u8 - 3, 0, 0],
        "format, length, empty SMSC"
    );
    assert_eq!(raw[4] & 0x23, 0x21, "SMS-SUBMIT asking for a report");
    let sent = ok(txn, wms::RAW_SEND).tlv(1, &[42, 0]).finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &sent));
    assert_eq!(m.sms.messages[0].entry.state, modem_ipc::sms::SENT);
    // SMS-STATUS-REPORT for reference 42: delivered
    let mut r = alloc::vec![0x06, 42, 11, 0x91];
    r.extend_from_slice(&HI_FROM);
    r.extend_from_slice(&[0x62, 0x11, 0x51, 0x01, 0x50, 0x00, 0x61]);
    r.extend_from_slice(&[0x62, 0x11, 0x51, 0x01, 0x50, 0x20, 0x61]);
    r.push(0);
    m.handle(&mut f, &transfer(7, &r));
    let e = m.sms.messages[0].entry;
    assert_eq!((e.id, e.state), (id, modem_ipc::sms::DELIVERED));
    assert_eq!(m.status.sms_unread, 0);
}

#[test]
fn a_refused_send_fails_and_can_be_retried() {
    let (mut m, mut f) = (modem(), fake());
    assert_eq!(m.sms_send(&mut f, "+1 555 abc", "x"), Err(KERR_ARGUMENT));
    // queued while WMS isn't up, sent once it is
    let id = m.sms_send(&mut f, "+37491234567", "x").unwrap();
    assert!(f.sent.is_empty());
    m.handle(&mut f, &ns(WMS, 88));
    let (_, _, msg, txn) = req(f.sent.last().unwrap());
    assert_eq!(msg, wms::RAW_SEND);
    let refused = qmi::Builder::new(qmi::RESPONSE, txn, wms::RAW_SEND)
        .result(0x30)
        .finish();
    m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, 88, 0x27, &refused));
    assert_eq!(m.sms.messages[0].entry.state, modem_ipc::sms::FAILED);
    m.sms_edit(&mut f, modem_ipc::sms::EDIT_RETRY, id).unwrap();
    assert_eq!(req(f.sent.last().unwrap()).2, wms::RAW_SEND);
    assert_eq!(m.sms.messages[0].entry.state, modem_ipc::sms::SENDING);
    // no answer for a minute: failed again
    advance(&mut m, &mut f, 61_000);
    assert_eq!(m.sms.messages[0].entry.state, modem_ipc::sms::FAILED);
}

#[test]
fn bus_packet_requires_bound_client_port_and_server_source() {
    let (mut m, mut f) = (modem(), fake());
    m.bind(&mut f).unwrap();
    assert_eq!(f.bound, CLIENTS);
    m.handle(&mut f, &ns(DMS, 68));
    let (_, _, id, txn) = req(&f.sent[0]);
    let payload = ok(txn, id).tlv(1, b"revision").finish();
    for (src, dst_port) in [((1, 68), 0x20), ((0, 69), 0x20), ((0, 68), 0x21)] {
        m.event(
            &mut f,
            Event::Packet {
                src,
                dst_port,
                payload: payload.clone(),
            },
        );
        assert!(m.revision.is_none());
        assert!(m.clients[0].pending.contains(&(txn, id)));
    }
    m.event(
        &mut f,
        Event::Packet {
            src: (0, 68),
            dst_port: 0x20,
            payload,
        },
    );
    assert_eq!(m.revision.as_deref(), Some("revision"));
    assert!(!m.clients[0].pending.contains(&(txn, id)));
}

#[test]
fn server_down_preserves_client_until_reset_invalidates_generation() {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(DMS, 68));
    let (_, _, id, txn) = req(&f.sent[0]);
    m.event(
        &mut f,
        Event::ServerDown(Server {
            service: DMS,
            instance: 1,
            node: 0,
            port: 68,
        }),
    );
    let payload = ok(txn, id).tlv(1, b"revision").finish();
    m.event(
        &mut f,
        Event::Packet {
            src: (0, 68),
            dst_port: 0x20,
            payload: payload.clone(),
        },
    );
    assert_eq!(m.revision.as_deref(), Some("revision"));
    m.status.airplane = true;
    m.event(
        &mut f,
        Event::Reset {
            subsystem: hub_ipc::Subsystem::Mss,
            generation: 9,
        },
    );
    assert_eq!(m.status.generation, 9);
    assert!(m.status.airplane);
    assert!(m.clients.is_empty());
    assert_eq!(m.status.pin_attempts, 255);
    m.event(
        &mut f,
        Event::Packet {
            src: (0, 68),
            dst_port: 0x20,
            payload,
        },
    );
    assert!(m.revision.is_none());
}

// D11: SIM PIN protection and PIN change, against a fake card only.
use modem_ipc::pin;

/// A card status TLV: one present card, a USIM (UPIN replaced when `upin`), PIN state `state`, `tries` left.
fn card_tlv(state: u8, tries: u8, upin: bool) -> Vec<u8> {
    let mut b = std::vec![255, 255, 0, 0, 0, 0, 0, 0, 1, 1, state, tries, 10, 0, 1];
    b.extend_from_slice(&[2, 7, 0, 0, 0, 0, 0, upin as u8, state, tries, 10, 3, 3, 10]);
    b
}
fn uim_reply(m: &mut Cellular, f: &mut Fake, msg: Vec<u8>) {
    m.handle(f, &from_modem(qrtr::TYPE_DATA, 55, 0x21, &msg));
}
fn card_ind(m: &mut Cellular, f: &mut Fake, state: u8, tries: u8, upin: bool) {
    let c = qmi::Builder::new(qmi::INDICATION, 1, uim::STATUS_IND)
        .tlv(0x10, &card_tlv(state, tries, upin))
        .finish();
    uim_reply(m, f, c);
}
/// A modem with UIM up and a card in `state` with 3 tries.
fn sim_modem(state: u8, upin: bool) -> (Cellular, Fake) {
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(UIM, 55));
    card_ind(&mut m, &mut f, state, 3, upin);
    (m, f)
}
fn last_req(f: &Fake) -> (u16, u16, Vec<u8>, Vec<u8>) {
    let (_, payload) = qrtr::decode(f.sent.last().unwrap()).unwrap();
    let q = qmi::Msg::parse(payload).unwrap();
    (
        q.id,
        q.txn,
        q.tlv(1).unwrap_or(&[]).to_vec(),
        q.tlv(2).unwrap_or(&[]).to_vec(),
    )
}
fn sent_count(f: &Fake, id: u16) -> usize {
    f.sent
        .iter()
        .filter(|p| qmi::Msg::parse(qrtr::decode(p).unwrap().1).is_some_and(|q| q.id == id))
        .count()
}
fn ids(m: &Cellular) -> (u32, u32, u8) {
    (
        m.status.protection.epoch,
        m.status.generation,
        m.status.pin_attempts,
    )
}

#[test]
fn pin_on_sends_the_exact_request_once_and_finishes_after_a_fresh_read() {
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    assert_eq!(
        (
            m.status.sim,
            m.status.protection.state,
            m.status.protection.pin_id
        ),
        (modem_ipc::sim::PRESENT, pin::DISABLED, pin::ID_PIN1)
    );
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"0123", true, e, g, t).unwrap();
    let (id, txn, session, info) = last_req(&f);
    assert_eq!(id, uim::SET_PIN_PROTECTION);
    assert_eq!(session, [6, 0]);
    assert_eq!(info, [1, 1, 4, b'0', b'1', b'2', b'3']); // the leading zero stays
    assert_eq!(m.take_pin_done(), None);
    uim_reply(&mut m, &mut f, ok(txn, id).finish());
    assert_eq!(m.take_pin_done(), None, "not before the card is read again");
    let (read_id, read_txn, ..) = last_req(&f);
    assert_eq!(read_id, UIM_GET_CARD_STATUS);
    // another card read (not ours) doesn't finish it
    let other = ok(read_txn.wrapping_add(7), read_id).tlv(0x10, &card_tlv(pin::VERIFIED, 3, false));
    uim_reply(&mut m, &mut f, other.finish());
    assert_eq!(m.take_pin_done(), None);
    let read = ok(read_txn, read_id).tlv(0x10, &card_tlv(pin::VERIFIED, 3, false));
    uim_reply(&mut m, &mut f, read.finish());
    assert_eq!(m.take_pin_done(), Some(0));
    assert_eq!(m.take_pin_done(), None, "once");
    assert_eq!(m.status.protection.state, pin::VERIFIED);
    assert_eq!(m.status.protection.epoch, e, "the same card");
    advance(&mut m, &mut f, 60_000);
    assert_eq!(sent_count(&f, uim::SET_PIN_PROTECTION), 1);
    assert!(!m.status.pending, "the shell's command state is untouched");
}

#[test]
fn a_wrong_pin_reports_the_cards_tries_and_change_pin_bytes() {
    let (mut m, mut f) = sim_modem(pin::VERIFIED, false);
    let (e, g, t) = ids(&m);
    assert_eq!(
        m.change_pin(&mut f, b"9753", b"12", e, g, t),
        Err(KERR_ARGUMENT)
    );
    m.change_pin(&mut f, b"9753", b"00864200", e, g, t).unwrap();
    let (id, txn, session, info) = last_req(&f);
    assert_eq!((id, session), (uim::CHANGE_PIN, std::vec![6, 0]));
    assert_eq!(info, b"\x01\x049753\x0800864200");
    let refused = qmi::Builder::new(qmi::RESPONSE, txn, id)
        .result(12)
        .tlv(0x10, &[2, 10])
        .finish();
    uim_reply(&mut m, &mut f, refused);
    assert_eq!(m.status.pin_attempts, 2);
    let (read_id, read_txn, ..) = last_req(&f);
    let read = ok(read_txn, read_id).tlv(0x10, &card_tlv(pin::VERIFIED, 2, false));
    uim_reply(&mut m, &mut f, read.finish());
    assert_eq!(m.take_pin_done(), Some(pin::WRONG));
    assert_eq!(m.status.pin_attempts, 2);
    assert_eq!(sent_count(&f, uim::CHANGE_PIN), 1);
    // no digit of either PIN in any log line
    for l in &f.logs {
        assert!(!l.contains("9753") && !l.contains("8642"), "{l}");
    }
}

#[test]
fn upin_cards_use_the_upin_id() {
    let (mut m, mut f) = sim_modem(pin::VERIFIED, true);
    assert_eq!(m.status.protection.pin_id, pin::ID_UPIN);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", false, e, g, t).unwrap();
    assert_eq!(last_req(&f).3, [3, 0, 4, b'1', b'2', b'3', b'4']);
}

#[test]
fn pin_requests_are_refused_unless_the_card_and_modem_are_as_seen() {
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    let (e, g, t) = ids(&m);
    let before = f.sent.len();
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e + 1, g, t),
        Err(pin::STALE)
    );
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g + 1, t),
        Err(pin::STALE)
    );
    assert_eq!(
        m.pin_protection(&mut f, b"12a4", true, e, g, t),
        Err(KERR_ARGUMENT)
    );
    assert_eq!(
        m.pin_protection(&mut f, b"123456789", true, e, g, t),
        Err(KERR_ARGUMENT)
    );
    // already off: turning it off, or changing it, needs it on
    assert_eq!(
        m.pin_protection(&mut f, b"1234", false, e, g, t),
        Err(KERR_NOT_READY)
    );
    assert_eq!(
        m.change_pin(&mut f, b"1234", b"5678", e, g, t),
        Err(KERR_NOT_READY)
    );
    // tries changed since the requester read them (D11 fix 4): stale, the one-try warning was about another try
    card_ind(&mut m, &mut f, pin::DISABLED, 2, false);
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g, t),
        Err(pin::STALE)
    );
    // tries unknown: nothing is sent
    card_ind(&mut m, &mut f, pin::DISABLED, 255, false);
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g, 255),
        Err(KERR_NOT_READY)
    );
    // PIN required (the start-up prompt's job), blocked, or no card: refused
    for state in [pin::REQUIRED, pin::BLOCKED, pin::PERM_BLOCKED] {
        card_ind(&mut m, &mut f, state, 3, false);
        let (e, g, t) = ids(&m);
        assert_eq!(
            m.pin_protection(&mut f, b"1234", true, e, g, t),
            Err(KERR_NOT_READY)
        );
    }
    assert_eq!(f.sent.len(), before, "nothing reached the card");
    // one at a time; VERIFY waits too
    card_ind(&mut m, &mut f, pin::DISABLED, 3, false);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g, t),
        Err(KERR_IN_USE)
    );
    m.status.sim = modem_ipc::sim::PIN_REQUIRED;
    assert_eq!(m.verify_pin(&mut f, b"1234"), Err(KERR_IN_USE));
}

#[test]
fn a_lost_answer_is_unknown_never_retried_and_a_late_one_changes_nothing() {
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    let (id, txn, ..) = last_req(&f);
    advance(&mut m, &mut f, PIN_MS - 1);
    assert_eq!(m.take_pin_done(), None);
    advance(&mut m, &mut f, PIN_MS);
    assert_eq!(m.take_pin_done(), Some(pin::RESULT_UNKNOWN));
    assert!(sent_count(&f, UIM_GET_CARD_STATUS) >= 2, "a read-only look");
    uim_reply(&mut m, &mut f, ok(txn, id).finish());
    let (read_id, read_txn, ..) = last_req(&f);
    let read = ok(read_txn, read_id).tlv(0x10, &card_tlv(pin::VERIFIED, 3, false));
    uim_reply(&mut m, &mut f, read.finish());
    assert_eq!(m.take_pin_done(), None);
    assert_eq!(
        m.status.protection.state,
        pin::VERIFIED,
        "the card's word counts"
    );
    advance(&mut m, &mut f, 120_000);
    assert_eq!(sent_count(&f, uim::SET_PIN_PROTECTION), 1);
    assert_eq!(
        sent_count(&f, uim::VERIFY_PIN),
        0,
        "never probed with VERIFY"
    );
}

#[test]
fn a_restart_or_a_card_swap_makes_the_result_unknown_under_a_new_epoch() {
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    m.event(
        &mut f,
        Event::Reset {
            subsystem: hub_ipc::Subsystem::Mss,
            generation: g + 1,
        },
    );
    assert_eq!(m.take_pin_done(), Some(pin::RESULT_UNKNOWN));
    assert!(m.status.protection.epoch != e && m.status.protection.epoch != 0);
    assert_eq!(m.status.pin_attempts, 255, "no inherited tries");
    assert_eq!(m.status.protection.state, pin::UNKNOWN);

    let (mut m, mut f) = sim_modem(pin::VERIFIED, false);
    let (e, g, t) = ids(&m);
    m.change_pin(&mut f, b"1234", b"4321", e, g, t).unwrap();
    let (id, txn, ..) = last_req(&f);
    let gone = qmi::Builder::new(qmi::INDICATION, 2, uim::STATUS_IND)
        .tlv(0x10, &[0, 0, 0, 0, 0, 0, 0, 0, 1, 0])
        .finish();
    uim_reply(&mut m, &mut f, gone);
    assert_eq!(m.take_pin_done(), Some(pin::RESULT_UNKNOWN));
    assert_eq!(m.status.pin_attempts, 255);
    assert_eq!(m.status.protection.pin_id, pin::ID_UNKNOWN);
    let removed = m.status.protection.epoch;
    assert_ne!(removed, e);
    // its late answer finishes nothing; the card that comes back is another epoch again
    uim_reply(&mut m, &mut f, ok(txn, id).finish());
    assert_eq!(m.take_pin_done(), None);
    card_ind(&mut m, &mut f, pin::VERIFIED, 3, false);
    assert_ne!(m.status.protection.epoch, removed);
}

#[test]
fn success_the_card_doesnt_show_is_unknown() {
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    let (id, txn, ..) = last_req(&f);
    uim_reply(&mut m, &mut f, ok(txn, id).finish());
    let (read_id, read_txn, ..) = last_req(&f);
    let read = ok(read_txn, read_id).tlv(0x10, &card_tlv(pin::DISABLED, 3, false));
    uim_reply(&mut m, &mut f, read.finish());
    assert_eq!(m.take_pin_done(), Some(pin::RESULT_UNKNOWN));
    // a failed read after success is unknown too
    let (mut m, mut f) = sim_modem(pin::DISABLED, false);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    let (id, txn, ..) = last_req(&f);
    uim_reply(&mut m, &mut f, ok(txn, id).finish());
    let (read_id, read_txn, ..) = last_req(&f);
    let failed = qmi::Builder::new(qmi::RESPONSE, read_txn, read_id)
        .result(3)
        .finish();
    uim_reply(&mut m, &mut f, failed);
    assert_eq!(m.take_pin_done(), Some(pin::RESULT_UNKNOWN));
}

#[test]
fn hwhub_lets_modemd_bind_its_services() {
    // hub-ipc can't depend on modem-ipc: the one place both SIDs meet
    assert_eq!(hub_ipc::sid::MODEMD, modem_ipc::SERVER_SID);
    for (service, _) in CLIENTS {
        assert_eq!(hub_ipc::service_owner(service), Some(hub_ipc::sid::MODEMD));
    }
}

/// `card_tlv` whose USIM has the AID `aid`.
fn card_tlv_aid(state: u8, tries: u8, aid: &[u8]) -> Vec<u8> {
    let mut b = std::vec![255, 255, 0, 0, 0, 0, 0, 0, 1, 1, state, tries, 10, 0, 1];
    b.extend_from_slice(&[2, 7, 0, 0, 0, 0, aid.len() as u8]);
    b.extend_from_slice(aid);
    b.extend_from_slice(&[0, state, tries, 10, 3, 3, 10]);
    b
}
fn card_ind_aid(m: &mut Cellular, f: &mut Fake, state: u8, aid: &[u8]) {
    let c = qmi::Builder::new(qmi::INDICATION, 1, uim::STATUS_IND)
        .tlv(0x10, &card_tlv_aid(state, 3, aid))
        .finish();
    uim_reply(m, f, c);
}

#[test]
fn another_application_is_a_new_epoch_and_the_request_keeps_the_card_slot_1_session() {
    const USIM: [u8; 7] = [0xa0, 0, 0, 0, 0x87, 0x10, 0x02];
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(UIM, 55));
    card_ind_aid(&mut m, &mut f, pin::DISABLED, &USIM);
    let (e, g, t) = ids(&m);
    // another application with the same PIN id on the same card is a new epoch: the old one is stale
    card_ind_aid(&mut m, &mut f, pin::DISABLED, &USIM[..5]);
    assert_ne!(ids(&m).0, e);
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g, t),
        Err(pin::STALE)
    );
    card_ind_aid(&mut m, &mut f, pin::DISABLED, &USIM);
    let (e, g, t) = ids(&m);
    m.pin_protection(&mut f, b"1234", true, e, g, t).unwrap();
    // card slot 1's session without the AID, as VERIFY and ModemManager send it: UIM ignores an AID for this
    // session type, and a real card's AID must not change the bytes
    assert_eq!(last_req(&f).2, [6, 0]);
}

#[test]
fn no_selected_application_sends_nothing() {
    // an AID longer than 16 bytes isn't one we can name
    let (mut m, mut f) = (modem(), fake());
    m.handle(&mut f, &ns(UIM, 55));
    card_ind_aid(&mut m, &mut f, pin::DISABLED, &[1; 17]);
    let (e, g, t) = ids(&m);
    let before = f.sent.len();
    assert_eq!(
        m.pin_protection(&mut f, b"1234", true, e, g, t),
        Err(KERR_NOT_READY)
    );
    assert_eq!(f.sent.len(), before);
}

// (C10) the data bearer
mod bearer {
    use super::*;
    use crate::data::{DPM_PORT, WDA_PORT, WDS_V4, WDS_V6};
    use modem_ipc::data as d;
    const WDS_SRV: u32 = 60;
    const WDA_SRV: u32 = 61;
    const DPM_SRV: u32 = 62;

    /// The txn of the last request `id` our `port` sent, if any.
    fn sent(f: &Fake, port: u32, id: u16) -> Option<u16> {
        f.sent.iter().rev().find_map(|s| {
            let (src, _, i, txn) = req(s);
            (src == port && i == id).then_some(txn)
        })
    }
    fn count(f: &Fake, port: u32, id: u16) -> usize {
        f.sent
            .iter()
            .filter(|s| (req(s).0, req(s).2) == (port, id))
            .count()
    }
    fn tlv_of(f: &Fake, port: u32, id: u16, t: u8) -> Option<Vec<u8>> {
        f.sent.iter().rev().find_map(|s| {
            let (h, pay) = qrtr::decode(s).unwrap();
            let m = qmi::Msg::parse(pay).unwrap();
            (h.src_port == port && m.id == id).then(|| m.tlv(t).map(<[u8]>::to_vec))?
        })
    }
    fn answer(m: &mut Cellular, f: &mut Fake, port: u32, b: qmi::Builder) {
        let srv = match port {
            WDA_PORT => WDA_SRV,
            DPM_PORT => DPM_SRV,
            _ => WDS_SRV,
        };
        m.handle(f, &from_modem(qrtr::TYPE_DATA, srv, port, &b.finish()));
    }
    fn ok_to(m: &mut Cellular, f: &mut Fake, port: u32, id: u16) {
        let txn = sent(f, port, id).expect("request sent");
        answer(m, f, port, ok(txn, id));
    }
    fn serving(m: &mut Cellular, f: &mut Fake, roaming: bool) {
        let ind = qmi::Builder::new(qmi::INDICATION, 1, nas::GET_SERVING_SYSTEM)
            .tlv(1, &[1, 1, 1, 2, 1, 8])
            .u8(0x10, u8::from(!roaming))
            .finish();
        m.handle(f, &from_modem(qrtr::TYPE_DATA, 51, NAS_PORT, &ind));
    }
    /// Registered on LTE (PS attached), IPA's handshake done, WDS and WDA up, data on.
    fn ready() -> (Cellular, Fake) {
        let (mut m, mut f) = (modem(), fake());
        m.state.ipa_up = true;
        m.state.ipa_ready = true;
        m.time_asked = true;
        m.handle(&mut f, &ns(NAS, 51));
        serving(&mut m, &mut f, false);
        m.handle(&mut f, &ns(wds::SERVICE, WDS_SRV));
        m.handle(&mut f, &ns(wda::SERVICE, WDA_SRV));
        m.set_data(true, false);
        (m, f)
    }
    fn settings4() -> Vec<u8> {
        qmi::Builder::new(qmi::RESPONSE, 0, 0)
            .u32(0x1e, 0x0a00_0002)
            .u32(0x20, 0x0a00_0001)
            .u32(0x21, 0xffff_ff00)
            .u32(0x15, 0x0808_0808)
            .u32(0x29, 1400)
            .finish()
    }
    /// One family from Bind Mux Data Port to its settings.
    fn family_up(m: &mut Cellular, f: &mut Fake, port: u32, handle: u32) {
        if sent(f, port, wds::BIND_MUX_DATA_PORT).is_some()
            && sent(f, port, wds::SET_IP_FAMILY).is_none()
        {
            ok_to(m, f, port, wds::BIND_MUX_DATA_PORT);
        }
        if sent(f, port, wds::SET_IP_FAMILY).is_some()
            && sent(f, port, wds::START_NETWORK).is_none()
        {
            ok_to(m, f, port, wds::SET_IP_FAMILY);
        }
        let txn = sent(f, port, wds::START_NETWORK).unwrap();
        answer(m, f, port, ok(txn, wds::START_NETWORK).u32(0x01, handle));
        let txn = sent(f, port, wds::GET_CURRENT_SETTINGS).unwrap();
        let mut b = ok(txn, wds::GET_CURRENT_SETTINGS);
        if port == WDS_V4 {
            let s = settings4();
            let src = qmi::Msg::parse(&s).unwrap();
            for t in [0x1e, 0x20, 0x21, 0x15, 0x29] {
                b = b.tlv(t, src.tlv(t).unwrap());
            }
        } else {
            let mut a = [0u8; 17];
            a[0] = 0x2a;
            a[16] = 64;
            b = b.tlv(0x25, &a);
        }
        answer(m, f, port, b);
    }
    fn up() -> (Cellular, Fake) {
        let (mut m, mut f) = ready();
        advance(&mut m, &mut f, 1000);
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        family_up(&mut m, &mut f, WDS_V4, 0x11);
        family_up(&mut m, &mut f, WDS_V6, 0x66);
        (m, f)
    }
    fn bearer(m: &Cellular) -> u8 {
        m.status.data.unwrap().bearer
    }

    #[test]
    fn opens_the_dpm_port_before_the_data_format() {
        let (mut m, mut f) = ready();
        m.handle(&mut f, &ns(crate::dpm::SERVICE, DPM_SRV));
        advance(&mut m, &mut f, 1000);
        assert_eq!(
            tlv_of(&f, DPM_PORT, crate::dpm::OPEN_PORT, 0x11).unwrap(),
            crate::dpm::HW_PORTS
        );
        assert_eq!(
            count(&f, WDA_PORT, wda::SET_DATA_FORMAT),
            0,
            "waits for DPM"
        );
        // refused (already open, say): WDA still goes, and decides
        let txn = sent(&f, DPM_PORT, crate::dpm::OPEN_PORT).unwrap();
        answer(
            &mut m,
            &mut f,
            DPM_PORT,
            qmi::Builder::new(qmi::RESPONSE, txn, crate::dpm::OPEN_PORT).result(26),
        );
        assert_eq!(count(&f, WDA_PORT, wda::SET_DATA_FORMAT), 1);
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        family_up(&mut m, &mut f, WDS_V4, 0x11);
        family_up(&mut m, &mut f, WDS_V6, 0x66);
        assert_eq!(bearer(&m), d::UP);
        assert_eq!(count(&f, DPM_PORT, crate::dpm::OPEN_PORT), 1);
    }

    #[test]
    fn brings_up_ipv4_and_ipv6_on_one_mux() {
        let (mut m, mut f) = ready();
        m.bind(&mut f).unwrap();
        assert!(f.bound.contains(&(wds::SERVICE, WDS_V4)));
        assert!(f.bound.contains(&(wds::SERVICE, WDS_V6)));
        assert!(f.bound.contains(&(wda::SERVICE, WDA_PORT)));
        // the profiles are read as soon as WDS is there
        assert!(sent(&f, WDS_V4, wds::GET_PROFILE_LIST).is_some());
        advance(&mut m, &mut f, 1000);
        assert_eq!(bearer(&m), d::CONNECTING);
        assert_eq!(
            tlv_of(&f, WDA_PORT, wda::SET_DATA_FORMAT, 0x17).unwrap(),
            [4, 0, 0, 0, 1, 0, 0, 0]
        );
        assert!(sent(&f, WDS_V4, wds::BIND_MUX_DATA_PORT).is_none());
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        assert_eq!(
            tlv_of(&f, WDS_V6, wds::BIND_MUX_DATA_PORT, 0x11).unwrap(),
            [1]
        );
        ok_to(&mut m, &mut f, WDS_V6, wds::BIND_MUX_DATA_PORT);
        assert_eq!(tlv_of(&f, WDS_V6, wds::SET_IP_FAMILY, 0x01).unwrap(), [6]);
        family_up(&mut m, &mut f, WDS_V4, 0x11);
        assert_eq!(bearer(&m), d::CONNECTING, "IPv6 still on its way");
        assert_eq!(m.link(), None);
        family_up(&mut m, &mut f, WDS_V6, 0x66);
        // no APN: the modem's default profile
        assert_eq!(tlv_of(&f, WDS_V4, wds::START_NETWORK, 0x31), None);
        assert_eq!(tlv_of(&f, WDS_V4, wds::START_NETWORK, 0x19).unwrap(), [4]);
        let s = m.status.data.unwrap();
        assert_eq!((s.bearer, s.v4, s.v6, s.enabled), (d::UP, true, true, true));
        let l = m.link().unwrap();
        assert!(l.up);
        assert_eq!(l.mtu, 1400);
        let v4 = l.v4.unwrap();
        assert_eq!(
            (v4.ip, v4.prefix, v4.gateway),
            ([10, 0, 0, 2], 24, [10, 0, 0, 1])
        );
        assert_eq!(v4.dns[0], [8, 8, 8, 8]);
        assert_eq!((l.v6.unwrap().ip[0], l.v6.unwrap().prefix), (0x2a, 64));
    }

    #[test]
    fn one_family_is_enough() {
        let (mut m, mut f) = ready();
        advance(&mut m, &mut f, 1000);
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        family_up(&mut m, &mut f, WDS_V4, 0x11);
        ok_to(&mut m, &mut f, WDS_V6, wds::BIND_MUX_DATA_PORT);
        ok_to(&mut m, &mut f, WDS_V6, wds::SET_IP_FAMILY);
        // the network gives no IPv6: call failed, verbose 3GPP reason 33
        let txn = sent(&f, WDS_V6, wds::START_NETWORK).unwrap();
        answer(
            &mut m,
            &mut f,
            WDS_V6,
            qmi::Builder::new(qmi::RESPONSE, txn, wds::START_NETWORK)
                .result(14)
                .tlv(0x11, &[6, 0, 33, 0]),
        );
        let s = m.status.data.unwrap();
        assert_eq!((s.bearer, s.v4, s.v6), (d::UP, true, false));
        assert!(m.link().unwrap().v6.is_none());
    }

    #[test]
    fn a_drop_takes_the_bearer_down_and_it_comes_back_after_a_backoff() {
        let (mut m, mut f) = up();
        let ind = qmi::Builder::new(qmi::INDICATION, 0, wds::PACKET_STATUS_IND)
            .tlv(0x01, &[1, 0])
            .tlv(0x11, &[3, 0, 0xd2, 0x07])
            .finish();
        m.handle(&mut f, &from_modem(qrtr::TYPE_DATA, WDS_SRV, WDS_V6, &ind));
        let s = m.status.data.unwrap();
        assert_eq!((s.bearer, s.reason_type, s.reason), (d::FAILED, 3, 2002));
        assert_eq!(m.link(), None);
        // the other family's call is stopped, by its handle; the dropped one needs none
        assert_eq!(
            tlv_of(&f, WDS_V4, wds::STOP_NETWORK, 1).unwrap(),
            0x11u32.to_le_bytes()
        );
        assert_eq!(count(&f, WDS_V6, wds::STOP_NETWORK), 0);
        let starts = count(&f, WDS_V4, wds::START_NETWORK);
        advance(&mut m, &mut f, 5000);
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), starts);
        advance(&mut m, &mut f, 6001);
        // bound and in its family already this generation: straight to Start Network, no data format again
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), starts + 1);
        assert_eq!(count(&f, WDA_PORT, wda::SET_DATA_FORMAT), 1);
        assert_eq!(count(&f, WDS_V4, wds::BIND_MUX_DATA_PORT), 1);
        family_up(&mut m, &mut f, WDS_V4, 0x12);
        family_up(&mut m, &mut f, WDS_V6, 0x67);
        assert_eq!(bearer(&m), d::UP);
        assert_eq!(m.status.data.unwrap().reason, 0);
    }

    #[test]
    fn failures_back_off_longer_each_time() {
        let (mut m, mut f) = ready();
        advance(&mut m, &mut f, 1000);
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        let fail = |m: &mut Cellular, f: &mut Fake| {
            for port in [WDS_V4, WDS_V6] {
                if sent(f, port, wds::SET_IP_FAMILY).is_none() {
                    ok_to(m, f, port, wds::BIND_MUX_DATA_PORT);
                    ok_to(m, f, port, wds::SET_IP_FAMILY);
                }
                let txn = sent(f, port, wds::START_NETWORK).unwrap();
                answer(
                    m,
                    f,
                    port,
                    qmi::Builder::new(qmi::RESPONSE, txn, wds::START_NETWORK).result(14),
                );
            }
        };
        fail(&mut m, &mut f);
        assert_eq!(bearer(&m), d::FAILED);
        let n = count(&f, WDS_V4, wds::START_NETWORK);
        advance(&mut m, &mut f, 6000);
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), n + 1, "5 s");
        fail(&mut m, &mut f);
        advance(&mut m, &mut f, 15_000);
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), n + 1);
        advance(&mut m, &mut f, 16_001);
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), n + 2, "then 10 s");
    }

    #[test]
    fn roaming_needs_its_switch() {
        let (mut m, mut f) = up();
        serving(&mut m, &mut f, true);
        advance(&mut m, &mut f, 2000);
        assert_eq!(bearer(&m), d::OFF);
        assert_eq!(m.link(), None);
        assert_eq!(count(&f, WDS_V4, wds::STOP_NETWORK), 1);
        assert_eq!(count(&f, WDS_V6, wds::STOP_NETWORK), 1);
        let starts = count(&f, WDS_V4, wds::START_NETWORK);
        advance(&mut m, &mut f, 60_000);
        assert_eq!(
            count(&f, WDS_V4, wds::START_NETWORK),
            starts,
            "refused while roaming"
        );
        m.set_data(true, true);
        advance(&mut m, &mut f, 60_010);
        assert_eq!(bearer(&m), d::CONNECTING);
        assert_eq!(count(&f, WDS_V4, wds::START_NETWORK), starts + 1);
        assert!(m.status.data.unwrap().roaming);
    }

    #[test]
    fn airplane_and_data_off_take_it_down() {
        let (mut m, mut f) = up();
        m.airplane(&mut f, true).unwrap();
        advance(&mut m, &mut f, 2000);
        assert_eq!((bearer(&m), m.link()), (d::OFF, None));
        assert_eq!(count(&f, WDS_V4, wds::STOP_NETWORK), 1);
        let (mut m, mut f) = up();
        m.set_data(false, false);
        advance(&mut m, &mut f, 2000);
        assert_eq!((bearer(&m), m.link()), (d::OFF, None));
        assert!(!m.status.data.unwrap().enabled);
        // without IPA's handshake nothing starts either
        let (mut m, mut f) = ready();
        m.state.ipa_ready = false;
        advance(&mut m, &mut f, 1000);
        assert_eq!(count(&f, WDA_PORT, wda::SET_DATA_FORMAT), 0);
    }

    #[test]
    fn a_modem_restart_keeps_the_settings_and_starts_over() {
        let (mut m, mut f) = up();
        m.set_mode(&mut f, d::MODE_3G).unwrap();
        m.event(
            &mut f,
            Event::Reset {
                subsystem: hub_ipc::Subsystem::Mss,
                generation: 2,
            },
        );
        assert_eq!(m.link(), None);
        let s = m.status.data.unwrap();
        assert_eq!((s.bearer, s.enabled, s.mode), (d::OFF, true, d::MODE_3G));
        // the lost SET_MODE completes; the mode goes again once NAS is back
        assert_eq!(m.take_mode_done(), Some(0));
        f.sent.clear();
        m.handle(&mut f, &ns(NAS, 51));
        assert_eq!(
            tlv_of(&f, NAS_PORT, nas::SET_SYSTEM_SELECTION, 0x11).unwrap(),
            [0x08, 0]
        );
        serving(&mut m, &mut f, false);
        m.handle(&mut f, &ns(wds::SERVICE, WDS_SRV));
        m.handle(&mut f, &ns(wda::SERVICE, WDA_SRV));
        advance(&mut m, &mut f, 1000);
        // a new generation: data format and binding again
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        assert!(sent(&f, WDS_V4, wds::BIND_MUX_DATA_PORT).is_some());
        family_up(&mut m, &mut f, WDS_V4, 0x21);
        family_up(&mut m, &mut f, WDS_V6, 0x22);
        assert_eq!(bearer(&m), d::UP);
    }

    #[test]
    fn wds_reappearing_drops_the_calls_without_stopping_them() {
        let (mut m, mut f) = up();
        m.handle(&mut f, &ns(wds::SERVICE, WDS_SRV));
        assert_eq!((bearer(&m), m.link()), (d::FAILED, None));
        assert_eq!(count(&f, WDS_V4, wds::STOP_NETWORK), 0);
        advance(&mut m, &mut f, 1000);
        assert_eq!(count(&f, WDS_V4, wds::BIND_MUX_DATA_PORT), 2, "bound again");
    }

    #[test]
    fn a_late_start_answer_after_teardown_is_stopped() {
        let (mut m, mut f) = ready();
        advance(&mut m, &mut f, 1000);
        ok_to(&mut m, &mut f, WDA_PORT, wda::SET_DATA_FORMAT);
        ok_to(&mut m, &mut f, WDS_V4, wds::BIND_MUX_DATA_PORT);
        ok_to(&mut m, &mut f, WDS_V4, wds::SET_IP_FAMILY);
        let txn = sent(&f, WDS_V4, wds::START_NETWORK).unwrap();
        m.set_data(false, false);
        advance(&mut m, &mut f, 2000);
        answer(
            &mut m,
            &mut f,
            WDS_V4,
            ok(txn, wds::START_NETWORK).u32(0x01, 0x99),
        );
        assert_eq!(
            tlv_of(&f, WDS_V4, wds::STOP_NETWORK, 1).unwrap(),
            0x99u32.to_le_bytes()
        );
        assert_eq!(bearer(&m), d::OFF);
    }

    #[test]
    fn an_unanswered_bring_up_times_out_and_starts_over() {
        let (mut m, mut f) = ready();
        advance(&mut m, &mut f, 1000);
        assert_eq!(count(&f, WDA_PORT, wda::SET_DATA_FORMAT), 1);
        advance(&mut m, &mut f, 61_000);
        assert_eq!(bearer(&m), d::FAILED);
        advance(&mut m, &mut f, 66_001);
        assert_eq!(count(&f, WDA_PORT, wda::SET_DATA_FORMAT), 2, "asked again");
    }

    #[test]
    fn mode_is_sent_and_answered() {
        let (mut m, mut f) = ready();
        assert_eq!(m.set_mode(&mut f, 9), Err(KERR_ARGUMENT));
        assert_eq!(
            m.set_mode(&mut f, d::MODE_AUTO),
            Ok(false),
            "the modem's own"
        );
        assert_eq!(m.set_mode(&mut f, d::MODE_LTE_3G), Ok(true));
        assert_eq!(m.set_mode(&mut f, d::MODE_2G), Err(KERR_IN_USE));
        let txn = sent(&f, NAS_PORT, nas::SET_SYSTEM_SELECTION).unwrap();
        assert_eq!(
            tlv_of(&f, NAS_PORT, nas::SET_SYSTEM_SELECTION, 0x18).unwrap(),
            [2, 0, 0, 0]
        );
        m.handle(
            &mut f,
            &from_modem(
                qrtr::TYPE_DATA,
                51,
                NAS_PORT,
                &qmi::Builder::new(qmi::RESPONSE, txn, nas::SET_SYSTEM_SELECTION)
                    .result(0)
                    .finish(),
            ),
        );
        assert_eq!(m.take_mode_done(), Some(0));
        assert_eq!(m.status.data.unwrap().mode, d::MODE_LTE_3G);
        assert_eq!(m.set_mode(&mut f, d::MODE_3G), Ok(true));
        let txn = sent(&f, NAS_PORT, nas::SET_SYSTEM_SELECTION).unwrap();
        m.handle(
            &mut f,
            &from_modem(
                qrtr::TYPE_DATA,
                51,
                NAS_PORT,
                &qmi::Builder::new(qmi::RESPONSE, txn, nas::SET_SYSTEM_SELECTION)
                    .result(3)
                    .finish(),
            ),
        );
        assert_eq!(m.take_mode_done(), Some(-1003));
        assert_eq!(
            m.status.data.unwrap().mode,
            d::MODE_LTE_3G,
            "the applied one"
        );
        // without IPA the modem stays voice-only: the mode waits
        let (mut m, mut f) = (modem(), fake());
        m.handle(&mut f, &ns(NAS, 51));
        assert_eq!(m.set_mode(&mut f, d::MODE_3G), Ok(false));
    }

    fn profiles(m: &mut Cellular, f: &mut Fake) {
        let reads = count(f, WDS_V4, wds::GET_PROFILE_SETTINGS);
        let txn = sent(f, WDS_V4, wds::GET_DEFAULT_PROFILE).unwrap();
        answer(m, f, WDS_V4, ok(txn, wds::GET_DEFAULT_PROFILE).u8(0x01, 1));
        let txn = sent(f, WDS_V4, wds::GET_PROFILE_LIST).unwrap();
        answer(
            m,
            f,
            WDS_V4,
            ok(txn, wds::GET_PROFILE_LIST).tlv(0x01, &[2, 0, 1, 0, 0, 2, 0]),
        );
        // one read at a time, in the list's order (16 at once would crowd the bearer's requests out)
        assert_eq!(count(f, WDS_V4, wds::GET_PROFILE_SETTINGS), reads + 1);
        for (id, name, pw) in [(1u8, &b"ucom"[..], &b""[..]), (2, b"Work", b"secret")] {
            let txn = f
                .sent
                .iter()
                .rev()
                .find_map(|s| {
                    let (h, pay) = qrtr::decode(s).unwrap();
                    let q = qmi::Msg::parse(pay).unwrap();
                    (h.src_port == WDS_V4
                        && q.id == wds::GET_PROFILE_SETTINGS
                        && q.tlv(1) == Some(&[0, id][..]))
                    .then_some(q.txn)
                })
                .unwrap();
            answer(
                m,
                f,
                WDS_V4,
                ok(txn, wds::GET_PROFILE_SETTINGS)
                    .tlv(0x10, name)
                    .u8(0x11, 3)
                    .tlv(0x14, b"internet")
                    .tlv(0x1c, pw)
                    .u8(0x1d, 0),
            );
        }
    }
    fn listed(m: &Cellular) -> Vec<(u8, bool, bool, bool, std::string::String)> {
        let mut b = [0u8; d::APN_LIST_ROOM];
        let (n, len) = m.apn_list(&mut b).unwrap();
        let mut out = Vec::new();
        let mut at = 0;
        while at < len {
            let (a, k) = modem_ipc::Apn::read(&b[at..len]).unwrap();
            assert_eq!(a.password, None);
            out.push((
                a.id,
                a.is_default,
                a.selected,
                a.has_password,
                a.name.into(),
            ));
            at += k;
        }
        assert_eq!(out.len(), n);
        out
    }

    #[test]
    fn a_saved_apn_is_answered_even_if_the_list_never_comes() {
        let (mut m, mut f) = up();
        profiles(&mut m, &mut f);
        let a = modem_ipc::Apn {
            name: "Mine",
            apn: "mine.example",
            ..Default::default()
        };
        m.apn_save(&mut f, &a).unwrap();
        let txn = sent(&f, WDS_V4, wds::CREATE_PROFILE).unwrap();
        answer(
            &mut m,
            &mut f,
            WDS_V4,
            ok(txn, wds::CREATE_PROFILE).tlv(0x01, &[0, 3]),
        );
        assert_eq!(m.apn_save(&mut f, &a), Err(KERR_IN_USE), "still listing");
        advance(&mut m, &mut f, 20_000);
        assert_eq!(m.take_apn_done(), Some(3));
    }

    #[test]
    fn apns_listed_saved_selected_and_deleted() {
        let (mut m, mut f) = up();
        assert_eq!(m.apn_list(&mut [0; 16]), Err(KERR_NOT_READY));
        profiles(&mut m, &mut f);
        assert_eq!(
            listed(&m),
            [
                (1, true, true, false, "ucom".into()),
                (2, false, false, true, "Work".into())
            ]
        );
        assert!(f.logs.iter().all(|l| !l.contains("secret")));
        // a new one; the password goes to the modem, never back
        let a = modem_ipc::Apn {
            auth: d::AUTH_PAP,
            ip: d::IP_V4,
            name: "Mine",
            apn: "mine.example",
            password: Some("hunter2"),
            ..Default::default()
        };
        m.apn_save(&mut f, &a).unwrap();
        assert_eq!(m.apn_save(&mut f, &a), Err(KERR_IN_USE));
        assert_eq!(
            tlv_of(&f, WDS_V4, wds::CREATE_PROFILE, 0x1c).unwrap(),
            b"hunter2"
        );
        let txn = sent(&f, WDS_V4, wds::CREATE_PROFILE).unwrap();
        answer(
            &mut m,
            &mut f,
            WDS_V4,
            ok(txn, wds::CREATE_PROFILE).tlv(0x01, &[0, 3]),
        );
        // answered once the list is read again: Settings lists right after the answer
        assert_eq!(m.take_apn_done(), None);
        profiles(&mut m, &mut f);
        assert_eq!(m.take_apn_done(), Some(3));
        assert!(f.logs.iter().all(|l| !l.contains("hunter2")));
        assert_eq!(
            m.apn_save(&mut f, &modem_ipc::Apn { id: 9, ..a }),
            Err(-1),
            "unknown id"
        );
        // selecting a profile restarts the bearer with it
        let stops = count(&f, WDS_V4, wds::STOP_NETWORK);
        assert_eq!(m.apn_select(&mut f, 7), Err(-1));
        m.apn_select(&mut f, 2).unwrap();
        assert_eq!(count(&f, WDS_V4, wds::STOP_NETWORK), stops + 1);
        advance(&mut m, &mut f, 2000);
        assert_eq!(tlv_of(&f, WDS_V4, wds::START_NETWORK, 0x31).unwrap(), [2]);
        assert_eq!(m.status.data.unwrap().profile, 2);
        // the default can't go; deleting the selected one goes back to the default
        assert_eq!(m.apn_delete(&mut f, 1), Err(-21));
        m.apn_delete(&mut f, 2).unwrap();
        let txn = sent(&f, WDS_V4, wds::DELETE_PROFILE).unwrap();
        answer(&mut m, &mut f, WDS_V4, ok(txn, wds::DELETE_PROFILE));
        assert_eq!(m.take_apn_done(), None);
        profiles(&mut m, &mut f);
        assert_eq!(m.take_apn_done(), Some(0));
        assert_eq!(m.status.data.unwrap().profile, 0);
        // and the list is read again
        assert!(count(&f, WDS_V4, wds::GET_PROFILE_LIST) >= 3);
    }
}
