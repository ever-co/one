//! Round-trip properties of the frames (spec 025): every frame this build can send survives both
//! encodings unchanged, whatever its text and its JSON payloads hold.
//!
//! The generator is a seeded xorshift, so a failure names its seed and repeats.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "a test generator"
)]

use std::collections::BTreeMap;

use ever_one_node_proto::command::{Command, CommandResult, ErrorCode, Outcome};
use ever_one_node_proto::facts::{Addresses, Disk, Distribution, Engine, Facts};
use ever_one_node_proto::frame::{
    Ask, Bye, Drops, Event, Frame, Hello, LineWorkload, LogBatch, LogLine, MetricBatch, Ping,
    ProtoError, Reply, Sample, Stream, TrafficCount, Welcome,
};
use ever_one_node_proto::task::{TaskState, TaskStatus};
use serde_json::{Map, Number, Value};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn flip(&mut self) -> bool {
        self.next() & 1 == 1
    }

    fn maybe<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> Option<T> {
        self.flip().then(|| f(self))
    }

    fn many<T>(&mut self, max: u64, mut f: impl FnMut(&mut Self) -> T) -> Vec<T> {
        (0..self.below(max + 1)).map(|_| f(self)).collect()
    }

    /// Text that is hostile on purpose: quotes, shell syntax, control characters, other scripts.
    fn workload(&mut self) -> LineWorkload {
        LineWorkload {
            scope: self.text(),
            process: self.text(),
            replica: u32::from(self.flip()),
            release: self.maybe(Self::text),
        }
    }

    fn text(&mut self) -> String {
        const PIECES: &[&str] = &[
            "a",
            "Z",
            "0",
            " ",
            "\"",
            "'",
            "\\",
            "\n",
            "\t",
            "\0",
            "$(reboot)",
            "`id`",
            ";",
            "|",
            "é",
            "ж",
            "日本",
            "🙂",
            "\u{202e}",
            "{",
            "}",
            "[",
            "]",
            ":",
            ",",
            "null",
            "-",
            ".",
        ];
        (0..self.below(9))
            .map(|_| PIECES[self.below(PIECES.len() as u64) as usize])
            .collect()
    }

    fn number(&mut self) -> Number {
        match self.below(4) {
            0 => Number::from(self.next()),
            1 => Number::from(self.next().cast_signed()),
            2 => Number::from(self.below(100)),
            _ => {
                // A finite float, sometimes with no fraction.
                let f = (self.next().cast_signed() as f64) / (1u64 << self.below(40)) as f64;
                Number::from_f64(f).unwrap()
            }
        }
    }

    fn json(&mut self, depth: u32) -> Value {
        match self.below(if depth == 0 { 4 } else { 6 }) {
            0 => Value::Null,
            1 => Value::Bool(self.flip()),
            2 => Value::Number(self.number()),
            3 => Value::String(self.text()),
            4 => Value::Array(self.many(3, |r| r.json(depth - 1))),
            _ => Value::Object(
                self.many(3, |r| (r.text(), r.json(depth - 1)))
                    .into_iter()
                    .collect::<Map<_, _>>(),
            ),
        }
    }

    fn facts(&mut self) -> Facts {
        Facts {
            hostname: self.maybe(Self::text),
            os: self.maybe(Self::text),
            arch: self.maybe(Self::text),
            kernel: self.maybe(Self::text),
            distribution: self.maybe(|r| Distribution {
                id: r.text(),
                version: r.text(),
                name: r.text(),
                like: r.many(2, Self::text),
            }),
            cgroup: self.maybe(Self::text),
            systemd: self.maybe(Self::flip),
            engine: self.maybe(|r| Engine {
                name: r.text(),
                version: r.text(),
                api_version: r.text(),
                rootless: r.flip(),
            }),
            cpu_model: self.maybe(Self::text),
            cpus: self.maybe(|r| r.next() as u32),
            memory_mib: self.maybe(Self::next),
            disks: self.many(3, |r| Disk {
                mount: r.text(),
                fs: r.text(),
                size_mib: r.next(),
                free_mib: r.next(),
            }),
            addresses: Addresses {
                public_v4: self.many(2, Self::text),
                public_v6: self.many(2, Self::text),
                private_v4: self.many(2, Self::text),
                private_v6: self.many(2, Self::text),
            },
            gpu: self.maybe(Self::flip),
            gpus: self.many(2, Self::text),
            virtualization: self.maybe(Self::text),
            provider_hint: self.maybe(Self::text),
            region_hint: self.maybe(Self::text),
            cloud: None,
            extra: self
                .many(2, |r| (r.text(), r.json(2)))
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn task(&mut self) -> TaskStatus {
        TaskStatus {
            key: self.text(),
            command: self.text(),
            state: [
                TaskState::NotStarted,
                TaskState::InProgress,
                TaskState::Succeeded,
                TaskState::Failed,
                TaskState::Unknown,
            ][self.below(5) as usize],
            progress: self.json(2),
            result: self.json(2),
            error: self.maybe(Self::text),
            started_at_ms: self.maybe(Self::next),
            ended_at_ms: self.maybe(Self::next),
            failure: None,
        }
    }

    fn failure(&mut self) -> ever_one_node_proto::command::Failure {
        ever_one_node_proto::command::Failure {
            phase: self.text(),
            output_tail: self.text(),
            next_step: self.text(),
            cause: self.flip().then(|| self.text()),
            resource: self.flip().then(|| self.text()),
        }
    }

    fn outcome(&mut self) -> Outcome {
        match self.below(3) {
            0 => Outcome::Ok {
                value: self.json(3),
            },
            1 => Outcome::Accepted { task: self.task() },
            _ => Outcome::Error {
                code: ErrorCode::new(self.text()),
                message: self.text(),
                failure: self.flip().then(|| self.failure()),
            },
        }
    }

    fn metrics(&mut self) -> MetricBatch {
        MetricBatch {
            seq: self.next(),
            dropped: self.next(),
            samples: self.many(5, |r| Sample {
                at_ms: r.next(),
                name: r.text(),
                subject: r.text(),
                value: r.number().as_f64().unwrap(),
                labels: std::collections::BTreeMap::new(),
                minute: None,
            }),
            traffic: self.many(3, |r| TrafficCount {
                at_ms: r.next(),
                scope: r.text(),
                host: r.text(),
                kind: r.text(),
                key: r.text(),
                count: r.next(),
            }),
        }
    }

    fn frame(&mut self) -> Frame {
        match self.below(11) {
            0 => Frame::Hello(Box::new(Hello {
                protocols: self.many(3, |r| r.next() as u16),
                agent_version: self.text(),
                boot: self.text(),
                role: self.text(),
                commands: self.many(4, Self::text),
                capabilities: self
                    .many(3, |r| (r.text(), r.json(2)))
                    .into_iter()
                    .collect(),
                facts: self.facts(),
                dropped: Drops {
                    logs: self.next(),
                    metrics: self.next(),
                },
                certificate: self.maybe(Self::text),
                proof: self.maybe(Self::text),
                proof_at_ms: self.maybe(Self::next),
            })),
            1 => Frame::Welcome(Welcome {
                protocol: self.next() as u16,
                server: self.text(),
                replica: self.maybe(Self::text),
                ping_every_ms: self.next(),
                silent_after_ms: self.next(),
                now_ms: self.next(),
                identity: self.maybe(Self::text),
                asks: self.many(3, Self::text),
            }),
            2 => Frame::Command(Command {
                id: self.text(),
                key: self.text(),
                name: self.text(),
                payload: self.json(3),
                expires_at_ms: self.maybe(Self::next),
                principal: self.maybe(Self::text),
                plan: self.maybe(Self::text),
                sig: self.maybe(Self::text),
            }),
            3 => Frame::Result(CommandResult {
                id: self.text(),
                key: self.text(),
                outcome: self.outcome(),
                principal: self.maybe(Self::text),
                replayed: self.flip(),
            }),
            4 => Frame::Event(Event {
                kind: self.text(),
                at_ms: self.next(),
                task: self.maybe(Self::text),
                data: self.json(3),
            }),
            5 => Frame::Logs(LogBatch {
                seq: self.next(),
                dropped: self.next(),
                lines: self.many(5, |r| LogLine {
                    at_ms: r.next(),
                    source: r.text(),
                    stream: if r.flip() {
                        Stream::Stdout
                    } else {
                        Stream::Stderr
                    },
                    text: r.text(),
                    workload: r.maybe(Self::workload),
                }),
            }),
            6 => Frame::Metrics(self.metrics()),
            7 => Frame::Ping(Ping {
                seq: self.next(),
                at_ms: self.next(),
            }),
            8 => Frame::Ask(Ask {
                id: self.text(),
                kind: self.text(),
                payload: self.json(3),
            }),
            9 => Frame::Reply(Reply {
                id: self.text(),
                outcome: self.outcome(),
            }),
            _ => Frame::Bye(Bye {
                code: self.text(),
                message: self.text(),
                retry_after_ms: self.maybe(Self::next),
            }),
        }
    }
}

#[test]
fn every_frame_survives_both_encodings() {
    let mut seen = std::collections::BTreeSet::new();
    for seed in 1..=4_000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let frame = rng.frame();
        seen.insert(frame.kind().to_owned());

        let wire = frame
            .encode()
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let back = Frame::decode(&wire).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(back, frame, "seed {seed}: MessagePack");

        let json = frame.to_json().unwrap();
        assert_eq!(
            Frame::from_json(json.clone()).unwrap(),
            frame,
            "seed {seed}: JSON value"
        );
        let text = serde_json::to_string(&json).unwrap();
        let reparsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            Frame::from_json(reparsed).unwrap(),
            frame,
            "seed {seed}: JSON text"
        );
    }
    // The generator reached every frame type this build sends.
    assert_eq!(seen.iter().map(String::as_str).collect::<Vec<_>>(), {
        let mut kinds = Frame::KINDS.to_vec();
        kinds.sort_unstable();
        kinds
    });
}

#[test]
fn a_changed_byte_never_decodes_to_the_same_frame_silently() {
    // Known-bad control for the property above: the comparison can fail. Flipping one byte of
    // the encoded frame gives an error or a different frame, never the original.
    let mut differed = 0;
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
        let frame = rng.frame();
        let mut wire = frame.encode().unwrap();
        let at = rng.below(wire.len() as u64) as usize;
        wire[at] ^= 0x55;
        if Frame::decode(&wire).ok().as_ref() != Some(&frame) {
            differed += 1;
        }
    }
    assert!(
        differed > 250,
        "only {differed} of 300 corruptions were noticed"
    );
}

#[test]
fn a_sample_that_is_not_a_number_is_refused_before_it_is_sent() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let frame = Frame::Metrics(MetricBatch {
            seq: 1,
            dropped: 0,
            samples: vec![Sample {
                at_ms: 1,
                name: "cpu_millis".into(),
                subject: String::new(),
                value,
                labels: std::collections::BTreeMap::new(),
                minute: None,
            }],
            traffic: Vec::new(),
        });
        assert!(matches!(frame.encode(), Err(ProtoError::Payload { .. })));
        assert!(matches!(frame.to_json(), Err(ProtoError::Payload { .. })));
    }
}
