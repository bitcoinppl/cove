//! The directory sees only encrypted mailbox contents. Both peers use BIP 77 over OHTTP

use std::{collections::HashMap, io::Cursor, time::Duration};

use bitcoin::{
    Address, Amount, CompressedPublicKey, EcdsaSighashType, FeeRate, Network, OutPoint, Psbt,
    Transaction, TxIn, TxOut, Txid, Witness,
    absolute::LockTime,
    ecdsa,
    hashes::Hash as _,
    secp256k1::{Message, Secp256k1, SecretKey},
    sighash::SighashCache,
    transaction::Version,
};
use payjoin::{
    OhttpKeys, Request,
    directory::ENCAPSULATED_MESSAGE_BYTES,
    persist::{InMemoryPersister, OptionalTransitionOutcome, SessionPersister},
    receive::{
        InputPair,
        v2::{
            Initialized, ReceiveSession, Receiver, ReceiverBuilder, SessionEvent, replay_event_log,
        },
    },
};

const RELAY: &str = "https://receiver-relay.test";
const NETWORK: Network = Network::Signet;

// fixed test coins and deterministic signatures keep txids independent of OHTTP randomness
struct Coin(u8);

const SENDER: Coin = Coin(1);
const RECEIVER: Coin = Coin(2);
const PAYEE: Coin = Coin(3);

impl Coin {
    fn secret(&self) -> SecretKey {
        SecretKey::from_slice(&[self.0; 32]).unwrap()
    }

    fn address(&self) -> Address {
        let key = self.secret().public_key(&Secp256k1::new());
        Address::p2wpkh(&CompressedPublicKey(key), NETWORK)
    }

    fn output(&self, sats: u64) -> TxOut {
        TxOut { value: Amount::from_sat(sats), script_pubkey: self.address().script_pubkey() }
    }

    fn sign(&self, psbt: &mut Psbt, index: usize) {
        let secp = Secp256k1::new();
        let coin = psbt.inputs[index].witness_utxo.as_ref().unwrap();
        assert_eq!(coin.script_pubkey, self.address().script_pubkey());
        let hash = SighashCache::new(&psbt.unsigned_tx)
            .p2wpkh_signature_hash(index, &coin.script_pubkey, coin.value, EcdsaSighashType::All)
            .unwrap();

        let sig = secp.sign_ecdsa(&Message::from(hash), &self.secret());
        psbt.inputs[index].final_script_witness = Some(Witness::p2wpkh(
            &ecdsa::Signature::sighash_all(sig),
            &self.secret().public_key(&secp),
        ));
    }
}

pub(crate) fn original(seed: u64) -> Psbt {
    let previous_output = OutPoint::new(Txid::hash(&seed.to_le_bytes()), 0);
    let mut psbt = Psbt::from_unsigned_tx(Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn { previous_output, ..Default::default() }],
        output: vec![PAYEE.output(99_500)],
    })
    .unwrap();

    psbt.inputs[0].witness_utxo = Some(SENDER.output(100_000));
    SENDER.sign(&mut psbt, 0);
    psbt
}

pub(crate) fn sign(mut proposal: Psbt, fallback: &Transaction) -> Transaction {
    assert_eq!(proposal.inputs.len(), 2);
    let i = proposal
        .unsigned_tx
        .input
        .iter()
        .position(|input| input.previous_output == fallback.input[0].previous_output)
        .unwrap();
    SENDER.sign(&mut proposal, i);

    let tx = proposal.extract_tx().unwrap();
    assert!(tx.input.iter().all(|input| !input.witness.is_empty()));
    assert_ne!(tx.compute_txid(), fallback.compute_txid());
    tx
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Reply {
    Proposal,
    Reject,
    Unknown,
    Invalid,
}

pub(crate) struct Directory {
    server: bitcoin_ohttp::Server,
    mail: HashMap<Vec<u8>, Vec<u8>>,
    receiver: Receiver<Initialized>,
    events: InMemoryPersister<SessionEvent>,
}

impl Directory {
    pub(crate) fn new(expired: bool) -> Self {
        let server: bitcoin_ohttp::Server =
            payjoin_mailroom::key_config::gen_ohttp_server_config().unwrap().into();
        let keys = OhttpKeys::decode(&server.config().encode().unwrap()).unwrap();
        let events = InMemoryPersister::default();
        let builder =
            ReceiverBuilder::new(PAYEE.address(), "https://directory.test", keys).unwrap();
        let builder = if expired { builder.with_expiration(Duration::ZERO) } else { builder };
        let receiver = builder.build().save(&events).unwrap();
        Self { server, receiver, events, mail: HashMap::new() }
    }

    pub(crate) fn endpoint(&self) -> String {
        self.receiver.pj_uri().extras().endpoint()
    }

    pub(crate) fn answer(&mut self, req: Request, method: &[u8], error: Option<u16>) -> Vec<u8> {
        let (bytes, ctx) = self.server.decapsulate(&req.body).unwrap();
        let message = bhttp::Message::read_bhttp(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(message.control().method(), Some(method));
        let path = message.control().path().unwrap();

        let (status, body) = match (error, method) {
            (Some(status), _) => (status, &[][..]),
            (None, b"POST") => {
                self.mail.insert(path.to_vec(), message.content().to_vec());
                (200, &[][..])
            }

            (None, b"GET") => match self.mail.get(path) {
                Some(body) => (200, body.as_slice()),
                None => (202, &[][..]),
            },

            _ => panic!("unexpected directory request"),
        };

        let mut response = bhttp::Message::response(bhttp::StatusCode::try_from(status).unwrap());
        response.write_content(body);

        // the mailroom response reserves 32 bytes for the nonce and 16 for the tag
        let mut padded = vec![0; ENCAPSULATED_MESSAGE_BYTES - 32 - 16];
        response.write_bhttp(bhttp::Mode::KnownLength, &mut padded.as_mut_slice()).unwrap();
        let reply = ctx.encapsulate(&padded).unwrap();
        assert_eq!(reply.len(), ENCAPSULATED_MESSAGE_BYTES);
        reply
    }

    pub(crate) fn respond(&mut self, reply: Reply, receiver_index: usize) {
        let (req, ctx) = self.receiver.create_poll_request(RELAY).unwrap();
        let bytes = self.answer(req, b"GET", None);
        let p = &self.events;
        let result = self.receiver.clone().process_response(&bytes, ctx).save(p).unwrap();
        let OptionalTransitionOutcome::Progress(original) = result else {
            panic!("directory did not deliver the original")
        };

        if matches!(reply, Reply::Reject | Reply::Unknown) {
            let error = original
                .check_broadcast_suitability(None, |_| Ok(false))
                .save(p)
                .unwrap_err()
                .fatal_state()
                .unwrap();

            let error = if matches!(reply, Reply::Unknown) {
                let session = replay(p, |event| match event {
                    SessionEvent::GotReplyableError(e) => SessionEvent::GotReplyableError(
                        e.with_extra("errorCode", "unknown-test-code"),
                    ),
                    other => other,
                });

                let ReceiveSession::HasReplyableError(error) = session else {
                    panic!("receiver did not recover the error")
                };

                error
            } else {
                error
            };

            let (req, ctx) = error.create_error_request(RELAY).unwrap();
            let bytes = self.answer(req, b"POST", None);
            error.process_error_response(&bytes, ctx).save(&self.events).unwrap();
            return;
        }

        let outpoint = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        let coin = InputPair::new_p2wpkh(RECEIVER.output(50_000), outpoint).unwrap();
        let payee = PAYEE.address().script_pubkey();
        original
            .check_broadcast_suitability(None, |_| Ok(true))
            .save(p)
            .unwrap()
            .check_inputs_not_owned(&mut |input| Ok(*input == outpoint))
            .save(p)
            .unwrap()
            .check_no_inputs_seen_before(&mut |_| Ok(false))
            .save(p)
            .unwrap()
            .identify_receiver_outputs(&mut |script| Ok(script == payee.as_script()))
            .save(p)
            .unwrap()
            .commit_outputs()
            .save(p)
            .unwrap()
            .contribute_inputs([coin])
            .unwrap()
            .commit_inputs()
            .save(p)
            .unwrap();

        // rust-payjoin inserts at random, so replay the seeded order before either peer signs
        let session = replay(p, |mut event| {
            if let SessionEvent::CommittedInputs { payjoin_psbt, .. } = &mut event
                && payjoin_psbt.unsigned_tx.input[receiver_index].previous_output != outpoint
            {
                payjoin_psbt.unsigned_tx.input.swap(0, 1);
                payjoin_psbt.inputs.swap(0, 1);
            }

            event
        });

        let ReceiveSession::WantsFeeRange(receiver) = session else {
            panic!("receiver did not recover committed inputs")
        };

        let proposal = receiver
            .apply_fee_range(None, Some(FeeRate::from_sat_per_vb_u32(10)))
            .save(p)
            .unwrap()
            .finalize_proposal(|psbt| {
                let mut psbt = psbt.clone();
                RECEIVER.sign(&mut psbt, receiver_index);
                Ok(psbt)
            })
            .save(p)
            .unwrap();

        let proposal = if matches!(reply, Reply::Invalid) {
            // send a real encrypted PSBT with a changed transaction version
            let session = replay(p, |mut event| {
                if let SessionEvent::FinalizedProposal(psbt) = &mut event {
                    psbt.unsigned_tx.version = Version::ONE;
                }
                event
            });

            let ReceiveSession::PayjoinProposal(proposal) = session else {
                panic!("receiver did not recover proposal")
            };

            proposal
        } else {
            proposal
        };

        let (req, ctx) = proposal.create_post_request(RELAY).unwrap();
        let bytes = self.answer(req, b"POST", None);
        proposal.process_response(&bytes, ctx).save(&self.events).unwrap();
    }
}

fn replay(
    events: &InMemoryPersister<SessionEvent>,
    edit: impl Fn(SessionEvent) -> SessionEvent,
) -> ReceiveSession {
    let edited = InMemoryPersister::default();
    for event in events.load().unwrap() {
        edited.save_event(edit(event)).unwrap();
    }

    replay_event_log(&edited).unwrap().0
}
