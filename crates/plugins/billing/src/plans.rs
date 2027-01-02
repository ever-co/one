//! The plan catalogue, the meter rates and the pure arithmetic of a period: what was spent, what
//! the limit is, and the standing that follows (spec 004 §2; rules R31–R35, R120–R126).
//!
//! Nothing here touches storage, so every rule is unit-tested. Entitlements are **derived** from
//! plan + status + usage every time and never stored (R32).

use std::collections::BTreeMap;

use ever_one_billing_api::{Meter, Standing};
use ever_one_payments_api::SubscriptionStatus;
use serde::{Deserialize, Serialize};

/// A plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The stable key (`hobby`, `pro`, `enterprise`), stored on the account.
    pub key: String,
    /// The display name.
    pub name: String,
    /// A one-line description.
    #[serde(default)]
    pub description: String,
    /// A flat monthly price in cents: 0 on every self-serve plan (spec 001 D18: no flat prices);
    /// `None` is contact sales. Kept for the page.
    pub price_minor: Option<i64>,
    /// Bought through a hosted checkout (Enterprise is arranged with sales).
    #[serde(default)]
    pub self_serve: bool,
    /// Units included per period, per meter (no roll-over, R122).
    #[serde(default)]
    pub included: BTreeMap<Meter, i64>,
    /// What the plan unlocks (R120): `byo_servers`, `byo_clouds`, `byo_kubernetes`, `sso`.
    #[serde(default)]
    pub features: Vec<String>,
    /// Counts the plan allows at once (R32): `servers` (compute), `sessions` (live consoles),
    /// `builders` (advisory: the page warns, nothing is blocked; spec 013). A limit left out is
    /// the operator's cap alone.
    #[serde(default)]
    pub limits: BTreeMap<String, i64>,
    /// What an active builder hour costs on this plan, in micro-USD (D18: 0 on Hobby, $0.10 on
    /// Pro and Enterprise). Metered per minute, no cap.
    #[serde(default)]
    pub builder_hour_micro_usd: i64,
    /// Nothing is refused, paused or charged: usage is only measured. True on the free plan of
    /// [`open_catalogue`] alone; a configured plan cannot claim it.
    #[serde(skip_deserializing)]
    pub unlimited: bool,
}

impl Plan {
    /// Whether the plan is paid (a subscription stands behind it).
    #[must_use]
    pub fn is_paid(&self) -> bool {
        self.key != HOBBY
    }

    /// Whether the plan unlocks `feature`.
    #[must_use]
    pub fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    /// What one unit of `meter` costs past what the plan includes: builder time is priced per
    /// plan, every other meter by the installation's rates. Nothing costs anything on an unlimited
    /// plan.
    #[must_use]
    pub const fn rate(&self, meter: Meter, rates: &Rates) -> Rate {
        if self.unlimited {
            return Rate::Whole(0);
        }
        match meter {
            Meter::BuilderSeconds => Rate::Ratio {
                micro_usd: self.builder_hour_micro_usd,
                per: 3_600,
            },
            other => rates.of(other),
        }
    }
}

/// The free plan's key.
pub const HOBBY: &str = "hobby";

/// Every feature a plan can unlock.
const EVERY_FEATURE: &[&str] = &["byo_servers", "byo_clouds", "byo_kubernetes", "sso"];

/// One plan's terms (the catalogue's table, one row per plan).
struct Terms<'a> {
    key: &'a str,
    name: &'a str,
    description: &'a str,
    price_minor: Option<i64>,
    self_serve: bool,
    included: &'a [(Meter, i64)],
    features: &'a [&'a str],
    limits: &'a [(&'a str, i64)],
    builder_hour_micro_usd: i64,
}

fn plan(t: &Terms<'_>) -> Plan {
    Plan {
        key: t.key.into(),
        name: t.name.into(),
        description: t.description.into(),
        price_minor: t.price_minor,
        self_serve: t.self_serve,
        included: t.included.iter().copied().collect(),
        features: t.features.iter().map(|f| (*f).to_owned()).collect(),
        limits: t
            .limits
            .iter()
            .map(|(k, v)| ((*k).to_owned(), *v))
            .collect(),
        builder_hour_micro_usd: t.builder_hour_micro_usd,
        unlimited: false,
    }
}

/// What an active builder hour costs on Pro and Enterprise: $0.10.
pub const BUILDER_HOUR_MICRO_USD: i64 = 100_000;

/// The default catalogue: plans and included runner time (D18), plus one always-on
/// environment's hosting on Hobby and ten on Pro (decision 1 of spec 004). No plan has a flat
/// price: builders pay by the active hour.
#[must_use]
pub fn default_catalogue() -> Vec<Plan> {
    vec![
        plan(&Terms {
            key: HOBBY,
            name: "Hobby",
            description: "A generous free tier for personal projects. One builder, free. No card \
                          required.",
            price_minor: Some(0),
            self_serve: false,
            included: &[
                (Meter::RunnerSeconds, 3_600),
                (Meter::HostingMinutes, 44_640),
                // $0.50 of model cost at cost (spec 004 decision 13): beyond it, prepaid credit.
                (Meter::AiCostMicroUsd, 500_000),
            ],
            features: &[],
            // Advisory (spec 013): the page warns past it; invites and roles are never blocked.
            limits: &[("builders", 1)],
            builder_hour_micro_usd: 0,
        }),
        plan(&Terms {
            key: "pro",
            name: "Pro",
            description: "For teams shipping hosted Ever projects: unlimited builders, billed per \
                          active hour.",
            price_minor: Some(0),
            self_serve: true,
            included: &[
                (Meter::RunnerSeconds, 100_000),
                (Meter::HostingMinutes, 446_400),
            ],
            features: &["byo_servers", "byo_clouds"],
            limits: &[],
            builder_hour_micro_usd: BUILDER_HOUR_MICRO_USD,
        }),
        plan(&Terms {
            key: "enterprise",
            name: "Enterprise",
            description: "Unlimited builders billed per active hour, custom usage, BYO Kubernetes, \
                          SSO and a dedicated support plan.",
            price_minor: None,
            self_serve: false,
            included: &[
                (Meter::RunnerSeconds, 5_000_000),
                (Meter::HostingMinutes, 4_464_000),
            ],
            features: EVERY_FEATURE,
            limits: &[],
            builder_hour_micro_usd: BUILDER_HOUR_MICRO_USD,
        }),
    ]
}

/// The catalogue of an installation that sells nothing: its free plan has every feature and no
/// limit. It keeps the free plan's key, so a team's account and the platform targets offered to
/// that plan stay as they are. The paid plans remain for a team whose subscription is still live.
#[must_use]
pub fn open_catalogue() -> Vec<Plan> {
    let free = plan(&Terms {
        key: HOBBY,
        name: "Self-hosted",
        description: "Every feature is included, with no limits.",
        price_minor: Some(0),
        self_serve: false,
        included: &[],
        features: EVERY_FEATURE,
        limits: &[],
        builder_hour_micro_usd: 0,
    });
    let unlimited = Plan {
        unlimited: true,
        ..free
    };
    let paid = default_catalogue().into_iter().filter(Plan::is_paid);
    std::iter::once(unlimited).chain(paid).collect()
}

/// A price per unit in micro-USD: a whole number per unit (`68`) or an exact ratio
/// (`{"micro_usd": 3000000, "per": 43800}`). Existing whole-number configs still parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Rate {
    /// Micro-USD per unit.
    Whole(i64),
    /// `micro_usd` per `per` units, computed exactly.
    Ratio {
        /// Micro-USD…
        micro_usd: i64,
        /// …per this many units.
        per: i64,
    },
}

impl Rate {
    /// `units` at this rate in micro-USD: `ceil(units × micro_usd / per)` in i128, saturating to
    /// i64; never negative, no floating point (constitution III). Settings refuse a ratio with a
    /// non-positive `per`; one costs nothing here.
    #[must_use]
    pub fn cost_micro(self, units: i64) -> i64 {
        if units <= 0 {
            return 0;
        }
        let (micro, per) = match self {
            Self::Whole(micro) => (micro, 1),
            Self::Ratio { micro_usd, per } => (micro_usd, per),
        };
        if per <= 0 || micro <= 0 {
            return 0;
        }
        let total = i128::from(units) * i128::from(micro);
        let per = i128::from(per);
        let ceil = (total + per - 1) / per;
        i64::try_from(ceil).unwrap_or(i64::MAX)
    }

    /// Whether the rate is usable: not negative, and a ratio's `per` is positive.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        match self {
            Self::Whole(micro) => micro >= 0,
            Self::Ratio { micro_usd, per } => micro_usd >= 0 && per > 0,
        }
    }
}

/// What one unit of each meter costs beyond what the plan includes, in micro-USD (D18:
/// time only; AI at cost; builder time priced per plan; the control plane in cents).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Rates {
    /// Per runner second (the `small` ephemeral cost, $0.0000675/s).
    pub runner_seconds: Rate,
    /// Per served environment minute ($6/month).
    pub hosting_minutes: Rate,
    /// Per node minute (the default size; the catalogue prices sizes).
    pub node_minutes: Rate,
    /// Per BYO server minute: exactly $3 per server per 730-hour month (R123).
    pub byo_server_minutes: Rate,
    /// Per micro-USD of model cost (1: at cost, R124; billing refuses any other).
    pub ai_cost_micro_usd: Rate,
}

/// The BYO server rate: $3 per 730-hour month, by the minute.
pub const BYO_SERVER_RATE: Rate = Rate::Ratio {
    micro_usd: 3_000_000,
    per: 43_800,
};

impl Default for Rates {
    fn default() -> Self {
        Self {
            runner_seconds: Rate::Whole(68),
            hosting_minutes: Rate::Whole(139),
            node_minutes: Rate::Whole(139),
            byo_server_minutes: BYO_SERVER_RATE,
            ai_cost_micro_usd: Rate::Whole(1),
        }
    }
}

impl Rates {
    /// The rate for `meter` (builder time is priced per plan: see [`Plan::rate`]).
    #[must_use]
    pub const fn of(&self, meter: Meter) -> Rate {
        match meter {
            Meter::RunnerSeconds => self.runner_seconds,
            Meter::HostingMinutes => self.hosting_minutes,
            Meter::NodeMinutes => self.node_minutes,
            Meter::ByoServerMinutes => self.byo_server_minutes,
            Meter::AiCostMicroUsd => self.ai_cost_micro_usd,
            // Priced per plan, see `Plan::rate`.
            Meter::BuilderSeconds => Rate::Whole(0),
            // Fixed: a cent is a cent.
            Meter::ControlPlaneCents => Rate::Whole(10_000),
        }
    }

    /// Every configurable rate, by name (for validation and the closed period's snapshot).
    #[must_use]
    pub const fn all(&self) -> [(&'static str, Rate); 5] {
        [
            ("runner_seconds", self.runner_seconds),
            ("hosting_minutes", self.hosting_minutes),
            ("node_minutes", self.node_minutes),
            ("byo_server_minutes", self.byo_server_minutes),
            ("ai_cost_micro_usd", self.ai_cost_micro_usd),
        ]
    }
}

/// One meter's line in a period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    /// The meter.
    pub meter: Meter,
    /// Units used.
    pub used: i64,
    /// Units included.
    pub included: i64,
    /// What the overage costs, in cents (rounded up).
    pub overage_minor: i64,
}

/// Micro-USD to cents, rounded up (a partial cent is a cent: the cap protects the customer).
#[must_use]
pub const fn micro_to_minor(micro: i64) -> i64 {
    if micro <= 0 {
        0
    } else {
        micro.saturating_add(9_999) / 10_000
    }
}

/// The period's lines and total spend (cents) on `plan`.
#[must_use]
pub fn spend(plan: &Plan, rates: &Rates, used: &BTreeMap<Meter, i64>) -> (Vec<Line>, i64) {
    let mut lines = Vec::new();
    let mut micro: i64 = 0;
    for meter in Meter::ALL {
        let used = used.get(&meter).copied().unwrap_or(0).max(0);
        let included = plan.included.get(&meter).copied().unwrap_or(0).max(0);
        let over = used.saturating_sub(included).max(0);
        let cost = plan.rate(meter, rates).cost_micro(over);
        micro = micro.saturating_add(cost);
        lines.push(Line {
            meter,
            used,
            included,
            overage_minor: micro_to_minor(cost),
        });
    }
    (lines, micro_to_minor(micro))
}

/// The plan that applies: a subscription that is not live falls back to Hobby (R126).
#[must_use]
pub fn effective<'a>(catalogue: &'a [Plan], key: &str, status: SubscriptionStatus) -> &'a Plan {
    let live = matches!(
        status,
        SubscriptionStatus::Active | SubscriptionStatus::Trialing | SubscriptionStatus::PastDue
    );
    let wanted = if live { key } else { HOBBY };
    catalogue
        .iter()
        .find(|p| p.key == wanted)
        .or_else(|| catalogue.iter().find(|p| p.key == HOBBY))
        .or_else(|| catalogue.first())
        .unwrap_or_else(|| unreachable_catalogue())
}

#[cold]
fn unreachable_catalogue() -> &'static Plan {
    // The settings refuse an empty catalogue; this keeps `effective` total without a panic.
    static HOBBY_PLAN: std::sync::OnceLock<Plan> = std::sync::OnceLock::new();
    HOBBY_PLAN.get_or_init(|| default_catalogue().remove(0))
}

/// How far into its limit a period is, and what that means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Position {
    /// Spent this period (cents).
    pub spent_minor: i64,
    /// What may be spent: the cap on a paid plan, plus prepaid credit (cents).
    pub limit_minor: i64,
    /// `spent / limit` in whole percent (100 when there is no limit and something was spent).
    pub percent: i64,
    /// At or past the alert threshold.
    pub alert: bool,
    /// The standing.
    pub standing: Standing,
}

/// The standing for a period (R34, R35, R121, R126).
///
/// - A provider-paused subscription (the Enterprise trial) is `TrialPaused`.
/// - Spending reaches the limit → `PausedByCap`: on a paid plan the limit is the cap plus credit;
///   on Hobby (or after cancellation) it is the credit alone, so included time running out pauses
///   new metered work until an upgrade or a top-up.
/// - Otherwise `PastDue` keeps full access, `Canceled` is Hobby, and the rest is `Active`.
#[must_use]
pub fn position(
    status: SubscriptionStatus,
    paid: bool,
    cap_minor: i64,
    wallet_minor: i64,
    spent_minor: i64,
    alert_percent: i64,
) -> Position {
    let limit = if paid {
        cap_minor.max(0).saturating_add(wallet_minor.max(0))
    } else {
        wallet_minor.max(0)
    };
    let percent = if limit > 0 {
        spent_minor.saturating_mul(100) / limit
    } else if spent_minor > 0 {
        100
    } else {
        0
    };
    let over = spent_minor > 0 && spent_minor >= limit;
    let standing = match status {
        SubscriptionStatus::Paused => Standing::TrialPaused,
        _ if over => Standing::PausedByCap,
        SubscriptionStatus::PastDue => Standing::PastDue,
        SubscriptionStatus::Canceled => Standing::Canceled,
        _ => Standing::Active,
    };
    Position {
        spent_minor,
        limit_minor: limit,
        percent,
        alert: limit > 0 && percent >= alert_percent,
        standing,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_billing_api::{Meter, Standing};
    use ever_one_payments_api::SubscriptionStatus as S;

    use super::{
        Rate, Rates, default_catalogue, effective, micro_to_minor, open_catalogue, position, spend,
    };

    fn used(pairs: &[(Meter, i64)]) -> BTreeMap<Meter, i64> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn labs_numbers_and_builder_time() {
        let c = default_catalogue();
        let keys: Vec<_> = c.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["hobby", "pro", "enterprise"]);
        let prices: Vec<_> = c.iter().map(|p| p.price_minor).collect();
        assert_eq!(
            prices,
            [Some(0), Some(0), None],
            "spec 001 D18: no flat price; Enterprise is contact sales"
        );
        let builder: Vec<_> = c.iter().map(|p| p.builder_hour_micro_usd).collect();
        assert_eq!(
            builder,
            [0, 100_000, 100_000],
            "$0.10 per active builder hour"
        );
        assert_eq!(c[0].limits["builders"], 1, "Hobby's one builder");
        assert!(!c[1].limits.contains_key("builders"), "unlimited builders");
        assert_eq!(c[0].included[&Meter::RunnerSeconds], 3_600);
        assert_eq!(c[1].included[&Meter::RunnerSeconds], 100_000);
        assert_eq!(c[2].included[&Meter::RunnerSeconds], 5_000_000);
        assert!(c[0].features.is_empty());
        assert!(c[1].has("byo_servers") && c[1].has("byo_clouds") && !c[1].has("byo_kubernetes"));
        assert!(c[2].has("byo_kubernetes") && c[2].has("sso"));
    }

    #[test]
    fn the_open_catalogue_changes_the_free_plan_alone() {
        let sold = default_catalogue();
        let open = open_catalogue();
        assert_eq!(open[1..], sold[1..], "a live subscription keeps its plan");
        let free = &open[0];
        assert_eq!(free.key, sold[0].key, "the accounts' plan is still found");
        assert!(free.unlimited && !free.is_paid());
        assert!(free.limits.is_empty());
        assert_eq!(free.features, sold[2].features, "every feature");
        let used: BTreeMap<_, _> = Meter::ALL.iter().map(|m| (*m, 1_000_000_000)).collect();
        let (lines, total) = spend(free, &Rates::default(), &used);
        assert_eq!(total, 0, "nothing is charged");
        assert!(lines.iter().all(|l| l.used == 1_000_000_000), "{lines:?}");
    }

    #[test]
    fn a_configured_plan_cannot_claim_to_be_unlimited() {
        let plan = serde_json::json!({
            "key": "pro", "name": "Pro", "price_minor": 0, "unlimited": true,
        });
        assert!(serde_json::from_value::<super::Plan>(plan).is_err());
    }

    #[test]
    fn builder_time_is_ten_cents_an_active_hour_with_no_cap() {
        let c = default_catalogue();
        let rates = Rates::default();
        for (seconds, cents) in [
            (3_600, 10),
            (5_400, 15),
            (576_000, 1_600),
            (3_600_000, 10_000),
        ] {
            let (_, total) = spend(&c[1], &rates, &used(&[(Meter::BuilderSeconds, seconds)]));
            assert_eq!(total, cents, "{seconds} s on Pro");
            let (_, total) = spend(&c[2], &rates, &used(&[(Meter::BuilderSeconds, seconds)]));
            assert_eq!(total, cents, "{seconds} s on Enterprise");
        }
    }

    #[test]
    fn builder_time_is_free_on_hobby() {
        let c = default_catalogue();
        let (lines, total) = spend(
            &c[0],
            &Rates::default(),
            &used(&[(Meter::BuilderSeconds, 1_000_000)]),
        );
        assert_eq!(total, 0);
        let line = lines
            .iter()
            .find(|l| l.meter == Meter::BuilderSeconds)
            .unwrap();
        assert_eq!((line.used, line.overage_minor), (1_000_000, 0));
    }

    #[test]
    fn byo_servers_cost_three_dollars_a_730_hour_month() {
        let c = default_catalogue();
        let rates = Rates::default();
        for (minutes, cents) in [(43_800, 300), (438_000, 3_000)] {
            let (_, total) = spend(&c[1], &rates, &used(&[(Meter::ByoServerMinutes, minutes)]));
            assert_eq!(total, cents, "{minutes} BYO server minutes");
        }
        assert_eq!(
            Rates::default().byo_server_minutes.cost_micro(1),
            69,
            "rounded up"
        );
        assert_eq!(Rate::Whole(68).cost_micro(10), 680);
        assert_eq!(Rate::Whole(68).cost_micro(-1), 0);
        assert_eq!(
            Rate::Ratio {
                micro_usd: 1,
                per: 0
            }
            .cost_micro(5),
            0
        );
        assert_eq!(
            Rate::Whole(i64::MAX).cost_micro(i64::MAX),
            i64::MAX,
            "saturates"
        );
    }

    #[test]
    fn rates_read_whole_numbers_and_ratios() {
        let whole: Rate = serde_json::from_value(serde_json::json!(68)).unwrap();
        assert_eq!(whole, Rate::Whole(68));
        let ratio: Rate =
            serde_json::from_value(serde_json::json!({ "micro_usd": 3_000_000, "per": 43_800 }))
                .unwrap();
        assert_eq!(ratio, super::BYO_SERVER_RATE);
        let rates: Rates =
            serde_json::from_value(serde_json::json!({ "runner_seconds": 100 })).unwrap();
        assert_eq!(rates.runner_seconds, Rate::Whole(100));
        assert_eq!(
            rates.byo_server_minutes,
            super::BYO_SERVER_RATE,
            "defaults kept"
        );
        assert_eq!(
            serde_json::to_value(Rate::Whole(1)).unwrap(),
            serde_json::json!(1)
        );
        assert!(Rate::Whole(0).is_valid() && !Rate::Whole(-1).is_valid());
        assert!(
            !Rate::Ratio {
                micro_usd: 1,
                per: 0
            }
            .is_valid()
        );
    }

    #[test]
    fn the_cap_counts_builder_time_and_the_control_plane() {
        let c = default_catalogue();
        let rates = Rates::default();
        // 75 % of a $100 cap from builder time alone: 750 active builder hours.
        let (_, spent) = spend(&c[1], &rates, &used(&[(Meter::BuilderSeconds, 2_700_000)]));
        assert_eq!(spent, 7_500);
        let p = position(S::Active, true, 10_000, 0, spent, 75);
        assert_eq!((p.alert, p.standing), (true, Standing::Active));
        // The cap from control-plane cents alone.
        let (_, spent) = spend(&c[1], &rates, &used(&[(Meter::ControlPlaneCents, 10_000)]));
        assert_eq!(spent, 10_000, "a cent is a cent");
        let p = position(S::Active, true, 10_000, 0, spent, 75);
        assert_eq!(p.standing, Standing::PausedByCap);
        // Both together.
        let (_, spent) = spend(
            &c[1],
            &rates,
            &used(&[
                (Meter::BuilderSeconds, 36_000),
                (Meter::ControlPlaneCents, 1_000),
            ]),
        );
        assert_eq!(spent, 100 + 1_000);
    }

    #[test]
    fn included_time_is_free_and_overage_rounds_up() {
        let c = default_catalogue();
        let rates = Rates::default();
        let mut used = BTreeMap::new();
        used.insert(Meter::RunnerSeconds, 3_600);
        assert_eq!(spend(&c[0], &rates, &used).1, 0);
        used.insert(Meter::RunnerSeconds, 3_601);
        assert_eq!(spend(&c[0], &rates, &used).1, 1, "68 micro-USD is a cent");
        used.insert(Meter::RunnerSeconds, 3_600 + 10_000);
        assert_eq!(spend(&c[0], &rates, &used).1, 68);
        used.insert(Meter::AiCostMicroUsd, 1_500_000);
        let (lines, total) = spend(&c[0], &rates, &used);
        assert_eq!(total, 68 + 100, "AI at cost, past Hobby's $0.50");
        assert_eq!(lines.len(), Meter::ALL.len());
        assert_eq!(micro_to_minor(0), 0);
        assert_eq!(micro_to_minor(-5), 0);
    }

    #[test]
    fn a_lapsed_subscription_is_hobby() {
        let c = default_catalogue();
        assert_eq!(effective(&c, "pro", S::Active).key, "pro");
        assert_eq!(effective(&c, "pro", S::PastDue).key, "pro", "R35");
        assert_eq!(effective(&c, "pro", S::Canceled).key, "hobby", "R126");
        assert_eq!(effective(&c, "pro", S::None).key, "hobby");
        assert_eq!(effective(&c, "gone", S::Active).key, "hobby");
    }

    #[test]
    fn the_cap_alerts_at_75_and_pauses_at_the_limit() {
        let p = position(S::Active, true, 10_000, 0, 7_400, 75);
        assert_eq!((p.alert, p.standing), (false, Standing::Active));
        let p = position(S::Active, true, 10_000, 0, 7_500, 75);
        assert_eq!((p.alert, p.standing), (true, Standing::Active));
        let p = position(S::Active, true, 10_000, 0, 10_000, 75);
        assert_eq!(p.standing, Standing::PausedByCap);
        // Raising the cap resumes.
        let p = position(S::Active, true, 20_000, 0, 10_000, 75);
        assert_eq!(p.standing, Standing::Active);
        // Credit extends the limit.
        let p = position(S::Active, true, 10_000, 5_000, 12_000, 75);
        assert_eq!(p.standing, Standing::Active);
    }

    #[test]
    fn hobby_pauses_when_included_time_runs_out_unless_topped_up() {
        assert_eq!(
            position(S::None, false, 10_000, 0, 0, 75).standing,
            Standing::Active
        );
        assert_eq!(
            position(S::None, false, 10_000, 0, 1, 75).standing,
            Standing::PausedByCap
        );
        assert_eq!(
            position(S::None, false, 10_000, 500, 1, 75).standing,
            Standing::Active
        );
    }

    #[test]
    fn past_due_keeps_access_and_a_paused_trial_pauses() {
        assert_eq!(
            position(S::PastDue, true, 10_000, 0, 10, 75).standing,
            Standing::PastDue
        );
        assert_eq!(
            position(S::Paused, true, 10_000, 0, 0, 75).standing,
            Standing::TrialPaused
        );
        assert_eq!(
            position(S::Canceled, false, 10_000, 0, 0, 75).standing,
            Standing::Canceled
        );
    }
}
