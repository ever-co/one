//! The exposure verdict of each listener (spec 080): how far its port is reachable, from its bind
//! address and, once a reader is installed, the host's firewall
//! ([`ever_one_discovery_api::exposure`]).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;

use ever_one_discovery_api::exposure::{self, Bind, Exposure, FirewallReader};
use ever_one_discovery_api::inventory::Item;
use ever_one_discovery_api::{Refiner, kinds};
use serde_json::Value;

/// Judges ports: the contract's verdict, with the host firewall's reader when one is installed.
/// None is yet (H30 fills the seam), so a bind beyond the machine is `unknown`.
#[derive(Debug, Clone, Default)]
pub struct Judge {
    reader: Option<Arc<dyn FirewallReader>>,
}

impl Judge {
    /// A judge that asks `reader` about binds beyond the machine.
    #[must_use]
    pub fn reading(reader: Arc<dyn FirewallReader>) -> Self {
        Self {
            reader: Some(reader),
        }
    }

    /// The verdict for `port` (none when there is no port to ask about) over `proto` bound at
    /// `address` (`None` for every address of both families), whose scope is `scope`;
    /// `published` when the container engine publishes it.
    #[must_use]
    pub fn judge(
        &self,
        scope: &str,
        address: Option<IpAddr>,
        proto: &str,
        port: Option<u64>,
        published: bool,
    ) -> Exposure {
        // No port, or one past 65535, is no port a firewall rule names: not asked, not checked.
        let Some(port) = port.and_then(|port| u16::try_from(port).ok()) else {
            return exposure::verdict(scope, None);
        };
        let bind = Bind {
            scope,
            address,
            proto,
            port,
            published,
        };
        exposure::judge(bind, self.reader.as_deref())
    }

    /// The verdict of a port a container publishes, as its `ports` fact writes it
    /// (`{host_ip, host, proto}`). A port with no host port is not asked about.
    #[must_use]
    pub fn published(&self, port: &Value) -> Exposure {
        let ip = port.get("host_ip").and_then(Value::as_str).unwrap_or("");
        let proto = port.get("proto").and_then(Value::as_str).unwrap_or("tcp");
        let host = port.get("host").and_then(Value::as_u64);
        self.judge(exposure::scope_of_text(ip), address(ip), proto, host, true)
    }

    /// A listener's verdict: its `exposure` fact when the [`Exposures`] refiner wrote one, else
    /// judged from its `scope` (a listener with no scope is not checked).
    #[must_use]
    pub fn listener(&self, item: &Item) -> Exposure {
        if let Some(verdict) = item.text(exposure::ATTR).and_then(Exposure::parse) {
            return verdict;
        }
        let port = item.attrs.get("port").and_then(Value::as_u64);
        let proto = item.text("proto").unwrap_or("tcp");
        let scope = item.text("scope").unwrap_or("any");
        let address = address(item.text("address").unwrap_or(""));
        self.judge(scope, address, proto, port, false)
    }
}

/// The address `text` writes (a listener's `address`, a published port's `host_ip`), `None` for
/// every address of both families: `*`, nothing, or text that is no address. An IPv4-mapped address
/// is the IPv4 address it maps, the family its traffic takes.
fn address(text: &str) -> Option<IpAddr> {
    let text = text.trim().trim_start_matches('[').trim_end_matches(']');
    text.parse()
        .ok()
        .map(|address: IpAddr| address.to_canonical())
}

/// Writes the `exposure` fact of every listener: its bind address's verdict, the host firewall's
/// answer included once a reader is installed. A listener the container engine publishes for a
/// container (no `cgroup_container` of its own, on a port a container publishes) is asked about
/// as published: its traffic takes the forward path, not the input chain.
#[derive(Debug, Clone, Default)]
pub struct Exposures {
    judge: Judge,
}

impl Exposures {
    /// The refiner with `judge`.
    #[must_use]
    pub fn new(judge: Judge) -> Self {
        Self { judge }
    }
}

impl Refiner for Exposures {
    fn id(&self) -> &'static str {
        "exposure"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        let mut published: BTreeSet<(u64, String)> = BTreeSet::new();
        for item in items.iter().filter(|item| item.kind == kinds::CONTAINER) {
            for port in item
                .attrs
                .get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(host) = port.get("host").and_then(Value::as_u64) {
                    let proto = port.get("proto").and_then(Value::as_str).unwrap_or("tcp");
                    published.insert((host, proto.to_owned()));
                }
            }
        }
        for item in items.iter_mut().filter(|item| item.kind == kinds::LISTENER) {
            let port = item.attrs.get("port").and_then(Value::as_u64);
            let proto = item.text("proto").unwrap_or("tcp").to_owned();
            let by_engine = item.text("cgroup_container").is_none()
                && port.is_some_and(|port| published.contains(&(port, proto.clone())));
            let scope = item.text("scope").unwrap_or("any").to_owned();
            let bound = address(item.text("address").unwrap_or(""));
            let verdict = self.judge.judge(&scope, bound, &proto, port, by_engine);
            item.attrs
                .insert(exposure::ATTR.to_owned(), verdict.as_str().into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::{Arc, Mutex};

    use ever_one_discovery_api::exposure::{Admits, Exposure, FirewallReader};
    use ever_one_discovery_api::inventory::Item;
    use ever_one_discovery_api::{Refiner, kinds};
    use serde_json::json;

    use super::{Exposures, Judge};

    /// One question to the firewall: protocol, bind address (`None`: every address), port, and
    /// whether the engine publishes it.
    type Asked = (String, Option<IpAddr>, u16, bool);

    /// A firewall that answers `admits` and records what it was asked.
    #[derive(Debug)]
    struct Answers {
        admits: Admits,
        asked: Mutex<Vec<Asked>>,
    }

    impl FirewallReader for Answers {
        fn admits(
            &self,
            proto: &str,
            bind: Option<IpAddr>,
            port: u16,
            published: bool,
        ) -> Option<Admits> {
            if let Ok(mut asked) = self.asked.lock() {
                asked.push((proto.to_owned(), bind, port, published));
            }
            Some(self.admits)
        }
    }

    fn listeners() -> Vec<Item> {
        vec![
            Item::new(kinds::LISTENER, "tcp/127.0.0.1:6379", ":6379/tcp")
                .attr("proto", "tcp")
                .attr("address", "127.0.0.1")
                .attr("port", 6379)
                .attr("scope", "loopback"),
            Item::new(kinds::LISTENER, "tcp/10.0.0.5:9100", ":9100/tcp")
                .attr("proto", "tcp")
                .attr("address", "10.0.0.5")
                .attr("port", 9100)
                .attr("scope", "private"),
            Item::new(kinds::LISTENER, "tcp/*:5432", ":5432/tcp")
                .attr("proto", "tcp")
                .attr("address", "*")
                .attr("port", 5432)
                .attr("scope", "any"),
            Item::new(kinds::LISTENER, "udp/203.0.113.9:53", ":53/udp")
                .attr("proto", "udp")
                .attr("address", "203.0.113.9")
                .attr("port", 53)
                .attr("scope", "public"),
            // The engine's proxy, listening for a container's published port.
            Item::new(kinds::LISTENER, "tcp/[::]:8080", ":8080/tcp")
                .attr("proto", "tcp")
                .attr("address", "::")
                .attr("port", 8080)
                .attr("scope", "any"),
            Item::new(kinds::CONTAINER, "web", "web").attr(
                "ports",
                json!([{"host_ip": "", "host": 8080, "container": 80, "proto": "tcp"}]),
            ),
        ]
    }

    fn verdicts(items: &[Item]) -> Vec<(&str, &str)> {
        items
            .iter()
            .filter(|i| i.kind == kinds::LISTENER)
            .map(|i| (i.key.as_str(), i.text("exposure").unwrap_or("")))
            .collect()
    }

    /// Without a reader (the default until H30): the bind decides what it can prove, and a bind
    /// beyond the machine is not checked.
    #[test]
    fn every_listener_gets_its_verdict_and_unknown_without_a_reader() {
        let mut items = listeners();
        Exposures::default().refine(&mut items);
        assert_eq!(
            verdicts(&items),
            [
                ("listener:tcp/127.0.0.1:6379", "local"),
                ("listener:tcp/10.0.0.5:9100", "private"),
                ("listener:tcp/*:5432", "unknown"),
                ("listener:udp/203.0.113.9:53", "unknown"),
                ("listener:tcp/[::]:8080", "unknown"),
            ]
        );
        // Idempotent.
        let before = items.clone();
        Exposures::default().refine(&mut items);
        assert_eq!(items, before);
    }

    /// With a reader: asked only about binds beyond the machine, and a port the engine publishes
    /// is asked about as published.
    #[test]
    fn a_reader_decides_binds_beyond_the_machine_and_knows_a_published_port() {
        let reader = Arc::new(Answers {
            admits: Admits::Nobody,
            asked: Mutex::new(Vec::new()),
        });
        let mut items = listeners();
        Exposures::new(Judge::reading(reader.clone())).refine(&mut items);
        assert_eq!(
            verdicts(&items),
            [
                ("listener:tcp/127.0.0.1:6379", "local"),
                ("listener:tcp/10.0.0.5:9100", "private"),
                ("listener:tcp/*:5432", "filtered"),
                ("listener:udp/203.0.113.9:53", "filtered"),
                ("listener:tcp/[::]:8080", "filtered"),
            ]
        );
        let ip = |text: &str| Some(text.parse::<IpAddr>().unwrap());
        let asked = reader.asked.lock().unwrap().clone();
        assert_eq!(
            asked,
            [
                ("tcp".to_owned(), None, 5432, false),
                ("udp".to_owned(), ip("203.0.113.9"), 53, false),
                ("tcp".to_owned(), ip("::"), 8080, true),
            ]
        );
    }

    /// An IPv4-mapped bind is asked about as the IPv4 address it maps, so the reader checks the
    /// rules of the family its traffic takes.
    #[test]
    fn a_mapped_bind_is_asked_about_as_the_ipv4_address_it_maps() {
        let reader = Arc::new(Answers {
            admits: Admits::Nobody,
            asked: Mutex::new(Vec::new()),
        });
        let judge = Judge::reading(reader.clone());
        let mapped = Item::new(
            kinds::LISTENER,
            "tcp/[::ffff:203.0.113.9]:5432",
            ":5432/tcp",
        )
        .attr("proto", "tcp")
        .attr("address", "::ffff:203.0.113.9")
        .attr("port", 5432)
        .attr("scope", "public");
        assert_eq!(judge.listener(&mapped), Exposure::Filtered);
        assert_eq!(
            judge.published(&json!({"host_ip": "[::ffff:0.0.0.0]", "host": 8080, "proto": "tcp"})),
            Exposure::Filtered
        );
        let ip = |text: &str| text.parse::<IpAddr>().ok();
        let asked = reader.asked.lock().unwrap().clone();
        assert_eq!(
            asked,
            [
                ("tcp".to_owned(), ip("203.0.113.9"), 5432, false),
                ("tcp".to_owned(), ip("0.0.0.0"), 8080, true),
            ]
        );
    }

    /// A published port with no host port, or a listener with none, is not asked about (no port 0);
    /// its bind beyond the machine is `unknown`. A published port is asked about with its host
    /// address, `None` for every address of both families.
    #[test]
    fn a_port_with_no_host_port_is_not_asked_about() {
        let reader = Arc::new(Answers {
            admits: Admits::Nobody,
            asked: Mutex::new(Vec::new()),
        });
        let judge = Judge::reading(reader.clone());
        assert_eq!(
            judge.published(&json!({"host_ip": "", "container": 5432, "proto": "tcp"})),
            Exposure::Unknown
        );
        let no_port = Item::new(kinds::LISTENER, "tcp/*:x", "x")
            .attr("proto", "tcp")
            .attr("scope", "any");
        assert_eq!(judge.listener(&no_port), Exposure::Unknown);
        assert_eq!(reader.asked.lock().unwrap().len(), 0, "nothing asked");
        // The control: with a host port, it is asked, with its host address.
        assert_eq!(
            judge.published(&json!({"host_ip": "0.0.0.0", "host": 5432, "proto": "tcp"})),
            Exposure::Filtered
        );
        assert_eq!(
            judge.published(&json!({"host_ip": "", "host": 5433, "proto": "tcp"})),
            Exposure::Filtered
        );
        let asked = reader.asked.lock().unwrap().clone();
        assert_eq!(
            asked,
            [
                (
                    "tcp".to_owned(),
                    "0.0.0.0".parse::<IpAddr>().ok(),
                    5432,
                    true
                ),
                ("tcp".to_owned(), None, 5433, true),
            ]
        );
    }
}
