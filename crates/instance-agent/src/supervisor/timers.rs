//! The timers of IA §7.3, §9.2–§9.3 and §10.1, turned once per tick: heartbeats, idle stalls
//! (back-dated), stuck alerts, the time cap, briefing timeouts, retries, deferred transitions, the
//! offline pause, clock skew, health frames, diary upserts and hour ends, usage batches, the spool.

use std::sync::atomic::Ordering;
use std::time::Duration;

use ever_one_instance_proto::link::{Body, Health, HealthRuntime, HealthTasks};
use ever_one_instance_proto::routes::InstanceState;
use serde_json::json;
use time::OffsetDateTime;
use tokio::time::Instant;

use super::{Supervisor, runtime_name};
use crate::adapters::StopMode;
use crate::store::Store;

impl Supervisor {
    #[allow(clippy::too_many_lines, reason = "one block per timer")]
    pub(super) async fn on_tick(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        let policy = self.d.config.policy.clone();
        let idle = self.dur(Duration::from_secs(
            60 * self.loop_value("idle_timeout_minutes", policy.idle_timeout_minutes),
        ));
        let stuck = self.dur(Duration::from_secs(
            60 * self.loop_value("stuck_after_minutes", policy.stuck_after_minutes),
        ));
        let cap_ms = i64::try_from(
            self.dur(Duration::from_secs(
                60 * self.loop_value("max_task_minutes", policy.max_task_minutes),
            ))
            .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let heartbeat = self.dur(Duration::from_secs(
            self.d.config.meter.heartbeat_secs.max(1),
        ));
        let briefing_limit = self.dur(Duration::from_secs(600));
        let grace = self.dur(Duration::from_secs(policy.stop_grace_secs));

        // Heartbeats (IA §9.2 rule 2).
        if now.duration_since(self.last_heartbeat) >= heartbeat {
            let window_start = self.last_heartbeat;
            self.last_heartbeat = now;
            if self.paused.is_none() && self.meter.state == InstanceState::Working {
                let active = self.live.values().any(|l| {
                    l.run_id.is_some() && (l.last_activity >= window_start || l.in_flight > 0)
                });
                if let Some(event) = self.meter.heartbeat(active, self.working_task()) {
                    let mut tx = self.d.store.begin().await?;
                    Store::spool_push(&mut tx, &event).await?;
                    tx.commit().await?;
                    self.d.meter_wake.notify_one();
                }
            }
        }

        let tasks: Vec<(String, String)> = self
            .tasks
            .values()
            .map(|t| (t.task_id.clone(), t.state.clone()))
            .collect();
        for (task_id, state) in tasks {
            let Some(live) = self.live.get(&task_id) else {
                continue;
            };
            // Deferred transitions that never saw their turn end.
            if let Some(deadline) = live.after_turn_deadline
                && now >= deadline
            {
                if live.after_turn.is_some() {
                    self.apply_after_turn(&task_id).await?;
                } else if live.run_id.is_some() {
                    self.stop_run(&task_id, StopMode::AtTurnBoundary { grace }, None);
                }
                if let Some(l) = self.live.get_mut(&task_id) {
                    l.after_turn_deadline = None;
                }
                continue;
            }
            match state.as_str() {
                "working" if live.run_id.is_some() && !live.stopping && self.paused.is_none() => {
                    let quiet =
                        live.in_flight == 0 && now.duration_since(live.last_activity) >= idle;
                    let worked = self.tasks.get(&task_id).map_or(0, |t| t.working_ms)
                        + live.working_since.map_or(0, |s| {
                            i64::try_from(now.duration_since(s).as_millis()).unwrap_or(0)
                        });
                    if quiet {
                        // Back-dated to the last activity, never below the last heartbeat (§9.2 rule 3).
                        let at = live.last_activity_mono;
                        self.park_for_operator(&task_id, "stalled", Some(at))
                            .await?;
                        self.alert(
                            "task.stalled",
                            Some(&task_id),
                            json!({ "idle_s": idle.as_secs() }),
                        )
                        .await;
                    } else if worked >= cap_ms {
                        self.park_for_operator(&task_id, "time_cap", None).await?;
                        self.alert(
                            "task.time_cap",
                            Some(&task_id),
                            json!({ "working_ms": worked }),
                        )
                        .await;
                    } else if !live.stuck_alerted && now.duration_since(live.last_progress) >= stuck
                    {
                        if let Some(l) = self.live.get_mut(&task_id) {
                            l.stuck_alerted = true;
                        }
                        self.alert(
                            "task.stuck",
                            Some(&task_id),
                            json!({ "minutes": stuck.as_secs() / 60 }),
                        )
                        .await;
                    }
                }
                "briefing" => {
                    if let Some(since) = live.briefing_since
                        && now.duration_since(since) >= briefing_limit
                        && !live.began
                    {
                        self.transition(&task_id, "failed", "briefing_timeout", None, None, false)
                            .await?;
                        continue;
                    }
                    if live.retry_at.is_some_and(|t| now >= t)
                        && live.run_id.is_none()
                        && self.can_work()
                    {
                        if let Some(l) = self.live.get_mut(&task_id) {
                            l.retry_at = None;
                        }
                        if live_workdir_missing(self, &task_id) {
                            self.brief(&task_id);
                        } else {
                            self.start_run(&task_id, false).await?;
                        }
                    }
                }
                "working" | "waiting_client" | "waiting_operator" | "review"
                    if live.retry_at.is_some_and(|t| now >= t)
                        && live.run_id.is_none()
                        && self.can_work() =>
                {
                    if let Some(l) = self.live.get_mut(&task_id) {
                        l.retry_at = None;
                    }
                    if live_workdir_missing(self, &task_id) {
                        let dir = self.recover_workdir(&task_id);
                        if let Some(l) = self.live.get_mut(&task_id) {
                            l.workdir = dir;
                        }
                    }
                    self.start_run(&task_id, true).await?;
                }
                _ => {}
            }
        }

        // Offline: no new tasks; running ones go `waiting_operator` after 30 minutes (§9.3).
        let connected = self.d.link.status.connected.load(Ordering::Relaxed);
        if connected {
            self.offline_since = None;
        } else {
            let since = *self.offline_since.get_or_insert(now);
            let limit = self.dur(Duration::from_secs(
                60 * self.d.config.link.offline_pause_after_minutes,
            ));
            if !self.offline_handled && now.duration_since(since) >= limit {
                self.offline_handled = true;
                let working: Vec<String> = self
                    .tasks
                    .values()
                    .filter(|t| t.state == "working")
                    .map(|t| t.task_id.clone())
                    .collect();
                for task_id in working {
                    self.park_for_operator(&task_id, "link_lost", None).await?;
                }
                self.stop_briefing_runs();
            }
        }

        // Health (IA §10.1), and the clock guards.
        if now.duration_since(self.last_health)
            >= self.dur(Duration::from_secs(
                self.d.config.link.health_interval_secs.max(1),
            ))
        {
            self.last_health = now;
            self.check_clock().await;
            self.outbox_depth = self
                .d
                .store
                .outbox_state()
                .await
                .map_or(0, |(depth, _)| depth);
            // The runtime's check runs off the loop (an adapter's probes may take seconds, the
            // watchdog and the hooks wait on this loop); its result comes back as an input.
            if let Some(adapter) = self.adapter()
                && !self.health_pending
            {
                self.health_pending = true;
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let health = adapter.health().await;
                    let _ = tx
                        .send(super::Input::RuntimeHealth {
                            version: health.version,
                            ok: health.ok,
                        })
                        .await;
                });
            }
            self.send_health();
            self.update_metrics().await;
        }

        // The diary: every 5 minutes, and `final` at the hour's end.
        let wall = OffsetDateTime::now_utc();
        if self.diary.hour_over(wall) {
            let closed = self.diary.roll(wall);
            self.write_diary(&closed).await?;
        } else if now.duration_since(self.last_diary) >= self.dur(Duration::from_secs(300)) {
            let record = self.diary.snapshot(wall);
            self.write_diary(&record).await?;
        }

        // Usage batches, every minute.
        if now.duration_since(self.last_usage_flush) >= self.dur(Duration::from_secs(60)) {
            self.flush_usage().await?;
        }

        // The spool (IA §9.3): capacity, age, pressure.
        if now.duration_since(self.last_trim) >= self.dur(Duration::from_secs(60)) {
            self.last_trim = now;
            let meter = self.d.config.meter;
            let dropped = self
                .d
                .store
                .spool_trim(meter.outbox_max_events, meter.outbox_max_age_days)
                .await?;
            if dropped > 0 {
                tracing::warn!(dropped, "meter: heartbeats dropped from a full spool");
            }
            let depth = self.d.store.spool_depth().await?;
            let pressure = depth * 2 >= meter.outbox_max_events;
            if pressure && !self.spool_pressure {
                self.alert("outbox.pressure", None, json!({ "depth": depth }))
                    .await;
            }
            self.spool_pressure = pressure;
            let _ = self.d.store.prune_handled().await;
        }

        // A release upgrade waits for a task boundary (IA §10.2 step 4).
        if self.pending_upgrade.is_some()
            && !self.upgrading
            && !self
                .tasks
                .values()
                .any(|t| matches!(t.state.as_str(), "working" | "briefing"))
            && let (Some(pin), Some(install)) =
                (self.pending_upgrade.take(), self.d.hooks.install.clone())
        {
            self.upgrading = true;
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let result = install(pin).await.map_err(|e| format!("{e:#}"));
                let _ = tx.send(super::Input::Installed(Box::new(result))).await;
            });
        }

        self.schedule().await
    }

    async fn write_diary(
        &mut self,
        record: &ever_one_instance_proto::link::DiaryRecord,
    ) -> anyhow::Result<()> {
        self.last_diary = Instant::now();
        let mut tx = self.d.store.begin().await?;
        Store::diary_put(
            &mut tx,
            &crate::diary::hour_key(record.hour_start),
            &serde_json::to_string(record)?,
            i64::from(record.revision),
        )
        .await?;
        Store::outbox_push(&mut tx, &Body::DiaryUpsert(Box::new(record.clone()))).await?;
        tx.commit().await?;
        self.d.link.outbox_written();
        Ok(())
    }

    fn recover_workdir(&self, task_id: &str) -> Option<std::path::PathBuf> {
        let live = self.live.get(task_id)?;
        let name = live
            .assign
            .repos
            .first()
            .map_or_else(|| "work".to_owned(), |r| r.full_name.replace('/', "__"));
        let task_dir: String = task_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        let dir = self.d.config.paths.tasks.join(task_dir).join(name);
        dir.exists().then_some(dir)
    }

    /// IA §9.3: `clock.skew` over 2 s; over 60 s no new working periods.
    pub(super) async fn check_clock(&mut self) {
        if !self.d.link.status.connected.load(Ordering::Relaxed) {
            return;
        }
        let offset = self.d.link.status.clock_offset_ms.load(Ordering::Relaxed);
        let abs = offset.unsigned_abs();
        let blocked = abs > 60_000;
        if abs > 2_000 && !self.skew_alerted {
            self.skew_alerted = true;
            let severity = if blocked { "high" } else { "warning" };
            self.alert_with("clock.skew", severity, None, json!({ "offset_ms": offset }))
                .await;
        } else if abs <= 2_000 {
            self.skew_alerted = false;
        }
        self.clock_blocked = blocked;
    }

    pub(super) fn send_health(&self) {
        let count = |s: &str| {
            u32::try_from(self.tasks.values().filter(|t| t.state == s).count()).unwrap_or(0)
        };
        let stats = crate::health::system_stats(&self.d.config.paths.tasks);
        let (used, budget) = self.d.relay.budget_state();
        let cert_h = std::fs::read_to_string(
            crate::identity::IdentityFiles::in_dir(&self.d.config.identity.dir).cert,
        )
        .ok()
        .and_then(|pem| crate::identity::cert_info(&pem).ok())
        .map_or(0, |c| {
            u32::try_from(((c.not_after - OffsetDateTime::now_utc()).whole_hours()).max(0))
                .unwrap_or(0)
        });
        let health = Health {
            state: self.meter.state,
            tasks: HealthTasks {
                working: count("working"),
                waiting_client: count("waiting_client"),
                waiting_operator: count("waiting_operator"),
                review: count("review"),
                queued: count("queued"),
            },
            release: self.release_label(),
            agent_version: crate::VERSION.to_owned(),
            image: self.d.config.image.clone(),
            runtime: HealthRuntime {
                kind: runtime_name(self.d.runtime),
                version: self.runtime_version.clone(),
                ok: self.adapter().is_some(),
            },
            load1: stats.load1,
            mem_used_pct: stats.mem_used_pct,
            disk_free_pct: stats.disk_free_pct,
            inodes_free_pct: stats.inodes_free_pct,
            clock_offset_ms: self.d.link.status.clock_offset_ms.load(Ordering::Relaxed),
            outbox_depth: self.outbox_depth,
            cert_expires_in_h: cert_h,
            lease_ok: self.lease_ok,
            egress_denied_5m: 0,
            budget_hour_used_pct: if budget == 0 {
                0
            } else {
                u32::try_from(used.saturating_mul(100).checked_div(budget).unwrap_or(0))
                    .unwrap_or(u32::MAX)
            },
            rejected_count: self.d.meter_rejected.load(Ordering::Relaxed),
        };
        self.d.link.send(Body::Health(Box::new(health)));
    }

    #[allow(clippy::too_many_lines, reason = "one block per series")]
    async fn update_metrics(&self) {
        let m = &self.d.metrics;
        m.clear("co_runtime_version");
        m.gauge(
            "co_runtime_version",
            &vec![
                ("agent_version", crate::VERSION.to_owned()),
                ("release", self.release_label()),
                (
                    "instance_proto_version",
                    ever_one_instance_proto::PROTO_VERSION.to_owned(),
                ),
            ],
            1.0,
        );
        for state in ["ready", "working", "waiting"] {
            let on = serde_json::to_value(self.meter.state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .as_deref()
                == Some(state);
            m.gauge(
                "co_runtime_state",
                &vec![("state", state.to_owned())],
                if on { 1.0 } else { 0.0 },
            );
        }
        for state in [
            "queued",
            "briefing",
            "working",
            "waiting_client",
            "waiting_operator",
            "review",
        ] {
            #[allow(clippy::cast_precision_loss, reason = "a small count")]
            let n = self.tasks.values().filter(|t| t.state == state).count() as f64;
            m.gauge("co_runtime_tasks", &vec![("state", state.to_owned())], n);
        }
        m.gauge(
            "co_runtime_adapter_healthy",
            &vec![("adapter", runtime_name(self.d.runtime))],
            if self.adapter().is_some() { 1.0 } else { 0.0 },
        );
        if let (Ok(spool), Ok((outbox, _))) = (
            self.d.store.spool_depth().await,
            self.d.store.outbox_state().await,
        ) {
            #[allow(clippy::cast_precision_loss, reason = "a depth")]
            {
                m.gauge(
                    "co_runtime_spool_depth",
                    &vec![("spool", "meter".to_owned())],
                    spool as f64,
                );
                m.gauge(
                    "co_runtime_spool_depth",
                    &vec![("spool", "outbox".to_owned())],
                    outbox as f64,
                );
            }
        }
        m.gauge(
            "co_runtime_link_connected",
            &vec![],
            if self.d.link.status.connected.load(Ordering::Relaxed) {
                1.0
            } else {
                0.0
            },
        );
        #[allow(clippy::cast_precision_loss, reason = "milliseconds to seconds")]
        m.gauge(
            "co_runtime_clock_offset_seconds",
            &vec![],
            self.d.link.status.clock_offset_ms.load(Ordering::Relaxed) as f64 / 1000.0,
        );
        let (used, budget) = self.d.relay.budget_state();
        #[allow(clippy::cast_precision_loss, reason = "a ratio")]
        m.gauge(
            "co_runtime_budget_hour_used_ratio",
            &vec![],
            if budget == 0 {
                0.0
            } else {
                used as f64 / budget as f64
            },
        );
        let stats = crate::health::system_stats(&self.d.config.paths.tasks);
        m.gauge("co_runtime_load1", &vec![], stats.load1);
        m.gauge(
            "co_runtime_mem_used_ratio",
            &vec![],
            f64::from(stats.mem_used_pct) / 100.0,
        );
        m.gauge(
            "co_runtime_disk_free_ratio",
            &vec![],
            f64::from(stats.disk_free_pct) / 100.0,
        );
        if let Some(info) = std::fs::read_to_string(
            crate::identity::IdentityFiles::in_dir(&self.d.config.identity.dir).cert,
        )
        .ok()
        .and_then(|pem| crate::identity::cert_info(&pem).ok())
        {
            #[allow(clippy::cast_precision_loss, reason = "seconds")]
            m.gauge(
                "co_runtime_cert_expiry_seconds",
                &vec![],
                (info.not_after - OffsetDateTime::now_utc()).whole_seconds() as f64,
            );
        }
    }
}

fn live_workdir_missing(s: &Supervisor, task_id: &str) -> bool {
    s.live.get(task_id).is_none_or(|l| l.workdir.is_none())
}
