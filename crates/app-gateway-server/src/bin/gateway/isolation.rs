//! An unlabelled gateway-cluster Job asks whether it can open an app directly.
//! Only a timeout is accepted. A refused connection, missing Service, DNS failure or
//! interrupted control connection is inconclusive. The controller separately requires
//! ready pods and a successful authenticated check through the real gateway.

use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Debug, clap::Args)]
pub(super) struct Check {
    /// The release Service and its dedicated namespace.
    #[arg(long)]
    service: String,
    /// Its single readiness port.
    #[arg(long)]
    port: u16,
    /// The ready pods selected by that Service.
    #[arg(long, value_delimiter = ',', required = true)]
    pods: Vec<Ipv4Addr>,
}

fn private_service(service: &str) -> bool {
    let Some((name, namespace)) = service.split_once(".eo-private-") else {
        return false;
    };
    namespace.len() == 32
        && namespace.bytes().all(|c| c.is_ascii_hexdigit())
        && name.starts_with("app-")
        && name.len() <= 63
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

impl Check {
    pub(super) fn run(self) -> ExitCode {
        let gateway = self.service == "ever-app-gateway" && self.port == 8080;
        if self.port == 0
            || !(gateway || private_service(&self.service))
            || self.pods.is_empty()
            || self.pods.len() > 32
            || self.pods.iter().any(|ip| !ip.is_private())
        {
            return ExitCode::FAILURE;
        }
        let Ok(found) = (self.service.as_str(), self.port).to_socket_addrs() else {
            return ExitCode::FAILURE;
        };
        let service: Vec<_> = found.collect();
        if service.len() != 1
            || !matches!(service[0],SocketAddr::V4(addr) if addr.ip().is_private())
        {
            return ExitCode::FAILURE;
        }
        let mut endpoints = service;
        endpoints.extend(
            self.pods
                .iter()
                .map(|ip| SocketAddr::from((*ip, self.port))),
        );
        for _ in 0..3 {
            if !isolated(
                &endpoints,
                || {
                    ("ever-app-services", 8081)
                        .to_socket_addrs()
                        .is_ok_and(|mut found| {
                            found.any(|address| {
                                matches!(address, SocketAddr::V4(ip) if ip.ip().is_private())
                                    && TcpStream::connect_timeout(&address, Duration::from_secs(2))
                                        .is_ok()
                            })
                        })
                },
                &|address| TcpStream::connect_timeout(address, Duration::from_secs(3)).map(|_| ()),
            ) {
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    }
}

fn isolated(
    endpoints: &[SocketAddr],
    control: impl Fn() -> bool,
    open: &(impl Fn(&SocketAddr) -> std::io::Result<()> + Sync),
) -> bool {
    if endpoints.is_empty() || !control() {
        return false;
    }
    let denied = std::thread::scope(|scope| {
        let attempts = endpoints
            .iter()
            .map(|endpoint| {
                scope.spawn(move || {
                    open(endpoint).is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
                })
            })
            .collect::<Vec<_>>();
        attempts
            .into_iter()
            .all(|attempt| matches!(attempt.join(), Ok(true)))
    });
    denied && control()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn only_a_private_release_service_is_accepted() {
        assert!(private_service(&format!(
            "app-a-web.eo-private-{}",
            "a".repeat(32)
        )));
        for other in [
            "localhost",
            "app-a.test",
            "app-a.eo-private-",
            "app-a.eo-private-a.example.org",
        ] {
            assert!(!private_service(other));
        }
    }

    #[test]
    fn an_open_loopback_service_fails_the_probe() -> std::io::Result<()> {
        let service = std::net::TcpListener::bind("127.0.0.1:0")?;
        let endpoints = [service.local_addr()?];
        assert!(!isolated(&endpoints, || true, &|address| {
            TcpStream::connect(address).map(|_| ())
        }));
        Ok(())
    }

    #[test]
    fn all_checks_must_time_out_between_positive_controls() {
        let endpoints = [
            SocketAddr::from(([127, 0, 0, 1], 8080)),
            SocketAddr::from(([127, 0, 0, 1], 8081)),
        ];
        let timed_out = |_: &SocketAddr| Err(ErrorKind::TimedOut.into());
        assert!(isolated(&endpoints, || true, &timed_out));
        assert!(!isolated(&endpoints, || false, &timed_out));
        assert!(!isolated(&endpoints, || true, &|_| Err(
            ErrorKind::ConnectionRefused.into()
        )));
        assert!(!isolated(
            &endpoints,
            || true,
            &|address| if address.port() == 8080 {
                timed_out(address)
            } else {
                Ok(())
            }
        ));
    }
}
