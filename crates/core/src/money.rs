//! Money.
//!
//! Two rules govern this module, and both come from the money-path principle in the constitution
//! (shared with Ever Now, spec 001 D1):
//!
//! 1. **Money is stored and transported as `i64` minor units** — cents, not dollars. This matches
//!    the payment gateway's own wire format, so no conversion happens on the boundary and no
//!    conversion can round.
//! 2. **`f64` never touches money.** There is deliberately no constructor, no conversion and no
//!    arithmetic taking a float. Intermediate arithmetic that genuinely needs fractions (a
//!    percentage fee, a pro-rata tranche) goes through [`rust_decimal::Decimal`] and comes back
//!    to `i64` through an explicit, named rounding step.
//!
//! Every arithmetic operation is checked. Overflow is an error, never a wrap: a silently wrapped
//! balance is a financial incident.

use core::fmt;

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::error::{OneError, Result};

/// An ISO-4217 currency.
///
/// Only USD is settled today. The type exists as an enum rather than a bare marker so that adding a
/// currency is a compile error everywhere it matters, instead of a silently mixed-unit bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[non_exhaustive]
pub enum Currency {
    /// United States dollar. Two minor units.
    Usd,
}

impl Currency {
    /// The number of minor units in one major unit (the ISO-4217 exponent).
    #[must_use]
    pub const fn exponent(self) -> u32 {
        match self {
            Self::Usd => 2,
        }
    }

    /// The ISO-4217 alphabetic code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
        }
    }

    /// Parses an ISO-4217 alphabetic code.
    ///
    /// The inverse of [`Currency::code`], for values coming back off storage or the wire. An
    /// unknown code is an error, never a default: a stored currency this build cannot name is a row
    /// it must refuse to interpret, not one it may silently read as USD.
    ///
    /// # Errors
    /// [`OneError::Invalid`] if the code is not a currency this build knows.
    pub fn from_code(code: &str) -> Result<Self> {
        match code {
            "USD" => Ok(Self::Usd),
            other => Err(OneError::invalid(format!(
                "unknown currency code `{other}`"
            ))),
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// A monetary amount, held as signed minor units of a single currency.
///
/// Signed because the ledger is double-entry: a debit is the negative of its credit. Amounts that
/// must be positive (a bid, a claim) are validated at their own boundary, not by the type.
///
/// **Deliberately not `Ord`.** Ordering two amounts is only meaningful within one currency, and a
/// derived `Ord` would happily rank `USD 5` against a future `EUR 5` by field order — silently,
/// in a bid comparison. Use [`Money::checked_cmp`], which makes the currency check unavoidable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    /// Signed minor units — cents for USD.
    minor: i64,
    /// The currency these minor units are denominated in.
    currency: Currency,
}

impl Money {
    /// Constructs an amount from signed minor units.
    #[must_use]
    pub const fn from_minor(minor: i64, currency: Currency) -> Self {
        Self { minor, currency }
    }

    /// Zero, in the given currency.
    #[must_use]
    pub const fn zero(currency: Currency) -> Self {
        Self::from_minor(0, currency)
    }

    /// The signed minor units.
    #[must_use]
    pub const fn minor(self) -> i64 {
        self.minor
    }

    /// The currency.
    #[must_use]
    pub const fn currency(self) -> Currency {
        self.currency
    }

    /// True when the amount is exactly zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.minor == 0
    }

    /// True when the amount is strictly greater than zero.
    #[must_use]
    pub const fn is_positive(self) -> bool {
        self.minor > 0
    }

    /// Exact value as a decimal, for display and for intermediate arithmetic.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        Decimal::new(self.minor, self.currency.exponent())
    }

    /// Money as a person reads it: `$105.00`, or `105.00 EUR` outside the launch currency.
    ///
    /// Digit arithmetic on the minor units, never a float — the same rule the rest of this type
    /// keeps. It lives here because three surfaces had written the identical eleven lines
    /// independently (the checkout disclosures, the notification fan-out, and now the money-state
    /// line), and three copies of a money formatter is three places for one of them to start
    /// rounding differently from the ledger.
    ///
    /// `Display` is deliberately left alone: it renders `105.00 USD`, which is the log-and-error
    /// form, and changing it would silently rewrite every diagnostic in the workspace.
    #[must_use]
    pub fn to_display(self) -> String {
        let sign = if self.minor < 0 { "-" } else { "" };
        // `{:03}` guarantees at least one digit before the split, so 5 cents reads `$0.05`.
        let digits = format!("{:03}", self.minor.abs());
        let (whole, cents) = digits.split_at(digits.len() - 2);
        let code = self.currency.code();
        if code == "USD" {
            format!("{sign}${whole}.{cents}")
        } else {
            format!("{sign}{whole}.{cents} {code}")
        }
    }

    /// Parses a major-unit decimal string (`"12.34"`) into minor units.
    ///
    /// Deliberately takes a string, not a float: `"0.1"` is exact here and is not exact as `f64`.
    ///
    /// # Errors
    /// Returns [`OneError::Money`] if the text is not a decimal number, or if it carries more
    /// fractional digits than the currency has minor units (`"1.005"` in USD is a mistake, not a
    /// rounding request — say what you mean with [`Money::from_minor`]).
    pub fn parse_major(text: &str, currency: Currency) -> Result<Self> {
        let decimal: Decimal = text
            .parse()
            .map_err(|_| OneError::money(format!("`{text}` is not a decimal amount")))?;
        if decimal.scale() > currency.exponent() {
            return Err(OneError::money(format!(
                "`{text}` has more precision than {currency} allows ({} minor units)",
                currency.exponent()
            )));
        }
        Self::from_decimal(decimal, currency, RoundingStrategy::MidpointAwayFromZero)
    }

    /// Converts a decimal major-unit amount to minor units under an explicit rounding strategy.
    ///
    /// The strategy is a required argument on purpose: rounding money is a decision, and a caller
    /// that has not thought about it should not be able to express one by accident.
    ///
    /// # Errors
    /// Returns [`OneError::Money`] if the scaled value does not fit in an `i64`.
    pub fn from_decimal(
        value: Decimal,
        currency: Currency,
        strategy: RoundingStrategy,
    ) -> Result<Self> {
        let scale_factor = Decimal::from(10_i64.pow(currency.exponent()));
        let minor = (value * scale_factor).round_dp_with_strategy(0, strategy);
        let minor = i64::try_from(minor).map_err(|_| {
            OneError::money(format!(
                "{value} {currency} does not fit in i64 minor units"
            ))
        })?;
        Ok(Self::from_minor(minor, currency))
    }

    /// Adds two amounts of the same currency.
    ///
    /// # Errors
    /// [`OneError::Money`] on a currency mismatch or on overflow.
    pub fn checked_add(self, other: Self) -> Result<Self> {
        self.same_currency(other)?;
        let minor = self
            .minor
            .checked_add(other.minor)
            .ok_or_else(|| OneError::money("addition overflowed"))?;
        Ok(Self::from_minor(minor, self.currency))
    }

    /// Subtracts an amount of the same currency.
    ///
    /// # Errors
    /// [`OneError::Money`] on a currency mismatch or on overflow.
    pub fn checked_sub(self, other: Self) -> Result<Self> {
        self.same_currency(other)?;
        let minor = self
            .minor
            .checked_sub(other.minor)
            .ok_or_else(|| OneError::money("subtraction overflowed"))?;
        Ok(Self::from_minor(minor, self.currency))
    }

    /// Applies a rate to this amount and rounds to whole minor units under an explicit strategy.
    ///
    /// The strategy is an argument rather than a default because Ever has **two** rate rules and
    /// they disagree: a fee rounds up ([`Money::fee_at_rate`]) and the bid increment rounds to the
    /// nearer cent. With one default for both, the fee rule would silently be the increment's, and
    /// every sale whose fee was a fraction of a cent below the midpoint would under-charge the
    /// buyer and over-pay the seller by one cent.
    ///
    /// So this method is for the fractional quantities that **no rule** fixes the rounding of; a
    /// fee is not one of them, and must go through [`Money::fee_at_rate`].
    ///
    /// # Errors
    /// [`OneError::Money`] if the result does not fit in an `i64`.
    pub fn apply_rate(self, rate: Decimal, strategy: RoundingStrategy) -> Result<Self> {
        let product = self.to_decimal() * rate;
        Self::from_decimal(product, self.currency, strategy)
    }

    /// The fee on this amount at `rate`, rounded **up** to whole minor units.
    ///
    /// Up, not to the nearer cent, because the fee rule says up — and that is the whole reason. The
    /// rule is often justified as "the only convention where the two fees plus the net reconstruct
    /// the charge exactly", which is not literally true of this code: the sum reconstructs under
    /// ANY convention here, because [`Money::fee_split`] derives the net by subtraction rather than
    /// rounding it independently. Repeating a false technical claim in a comment is how the next
    /// reader "fixes" the rounding on the strength of it, so the rule stands as the authority it is
    /// and the arithmetic speaks for itself.
    ///
    /// A product that is already a whole number of minor units comes back unchanged, so a round
    /// $60 sale gains no phantom cent — round up is a ceiling, not an increment.
    ///
    /// **Refuses a negative base or a negative rate**, rather than returning a number that is
    /// quietly wrong. On a negative amount a ceiling rounds TOWARD zero, so a reversal would give
    /// back a cent less than was taken — a rounding rule chosen to favour the platform on the way
    /// in must not also favour it on the way out. No caller can reach it today (floors and claim
    /// amounts are guarded above zero), which is exactly why it is worth refusing now: the first
    /// caller who can will be a refund path, and a silent one-cent gain there is the kind of
    /// defect nobody finds by reading. Zero is not negative and stays zero.
    ///
    /// # Errors
    /// [`OneError::Money`] on a negative amount or rate, or if the result does not fit in `i64`.
    pub fn fee_at_rate(self, rate: Decimal) -> Result<Self> {
        if self.minor < 0 {
            return Err(OneError::money(
                "a fee is taken on a positive amount; reversing one is a separate operation",
            ));
        }
        if rate.is_sign_negative() && !rate.is_zero() {
            return Err(OneError::money("a fee rate cannot be negative"));
        }
        self.apply_rate(rate, RoundingStrategy::ToPositiveInfinity)
    }

    /// Splits an amount into `(fee, remainder)` by a fee rate, with **no money created or
    /// destroyed**.
    ///
    /// `fee + remainder == self`, always. This is the only correct way to compute a fee split:
    /// rounding each side independently can produce a pair that does not sum to the original.
    ///
    /// The fee side is [`Money::fee_at_rate`], rounded up. A split that is *not* a fee (a pro-rata
    /// tranche) is governed by no such rule and must state its own rounding through
    /// [`Money::apply_rate`] rather than borrow this one.
    ///
    /// # Errors
    /// [`OneError::Money`] on overflow.
    pub fn split_rate(self, rate: Decimal) -> Result<(Self, Self)> {
        let part = self.fee_at_rate(rate)?;
        let remainder = self.checked_sub(part)?;
        Ok((part, remainder))
    }

    /// Orders two amounts, refusing to compare across currencies.
    ///
    /// This is the only comparison Ever offers, and it is the one an auction needs: "is this bid
    /// higher than the standing bid?" must never be answered by comparing unlike units.
    ///
    /// # Errors
    /// [`OneError::Money`] on a currency mismatch.
    pub fn checked_cmp(self, other: Self) -> Result<core::cmp::Ordering> {
        self.same_currency(other)?;
        Ok(self.minor.cmp(&other.minor))
    }

    /// Whether `self` is strictly greater than `other`.
    ///
    /// # Errors
    /// [`OneError::Money`] on a currency mismatch.
    pub fn checked_gt(self, other: Self) -> Result<bool> {
        Ok(self.checked_cmp(other)? == core::cmp::Ordering::Greater)
    }

    fn same_currency(self, other: Self) -> Result<()> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(OneError::money(format!(
                "currency mismatch: {} and {}",
                self.currency, other.currency
            )))
        }
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.to_decimal(), self.currency)
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::{Decimal, RoundingStrategy};

    use super::{Currency, Money};

    const USD: Currency = Currency::Usd;

    #[test]
    fn parses_major_units_exactly() {
        assert_eq!(Money::parse_major("12.34", USD).unwrap().minor(), 1234);
        assert_eq!(Money::parse_major("0.01", USD).unwrap().minor(), 1);
        assert_eq!(Money::parse_major("100", USD).unwrap().minor(), 10_000);
    }

    #[test]
    fn rejects_more_precision_than_the_currency_has() {
        // "1.005" in USD is a mistake, not a rounding request.
        assert!(Money::parse_major("1.005", USD).is_err());
        assert!(Money::parse_major("nonsense", USD).is_err());
    }

    #[test]
    fn arithmetic_is_checked_and_currency_safe() {
        let a = Money::from_minor(500, USD);
        let b = Money::from_minor(250, USD);
        assert_eq!(a.checked_add(b).unwrap().minor(), 750);
        assert_eq!(a.checked_sub(b).unwrap().minor(), 250);
        assert!(Money::from_minor(i64::MAX, USD).checked_add(a).is_err());
    }

    #[test]
    fn fee_split_never_creates_or_destroys_money() {
        // The platform fee is 10%. The invariant that matters is part + remainder == whole,
        // including on amounts where 10% is not a whole number of cents.
        let rate = Decimal::new(10, 2); // 0.10
        for minor in [1_i64, 5, 99, 100, 333, 1_234, 9_999, 10_000, 123_456_789] {
            let whole = Money::from_minor(minor, USD);
            let (part, remainder) = whole.split_rate(rate).unwrap();
            assert_eq!(
                part.checked_add(remainder).unwrap(),
                whole,
                "split of {minor} minor units did not sum back to the whole"
            );
        }
    }

    #[test]
    fn buyer_and_seller_fees_on_a_100_dollar_bid() {
        // The fee rule: buyer pays bid + 10%; seller receives bid - 10%; Ever's gross is 20%.
        let bid = Money::parse_major("100.00", USD).unwrap();
        let rate = Decimal::new(10, 2);
        let buyer_fee = bid.fee_at_rate(rate).unwrap();
        let seller_fee = bid.fee_at_rate(rate).unwrap();
        let buyer_pays = bid.checked_add(buyer_fee).unwrap();
        let seller_receives = bid.checked_sub(seller_fee).unwrap();

        assert_eq!(buyer_pays.minor(), 11_000);
        assert_eq!(seller_receives.minor(), 9_000);
        assert_eq!(
            buyer_pays.checked_sub(seller_receives).unwrap().minor(),
            2_000,
            "Ever's gross must be 20% of the bid"
        );
    }

    /// **Round up on both sides**. $60.03 is the smallest natural bid where the two conventions
    /// disagree — 5% of it is exactly 300.15¢, a fraction *below* the midpoint, so
    /// half-away-from-zero rounds it DOWN to 300¢ and the fee rule wants 301¢. On a whole-cent bid
    /// the conventions agree and the defect is invisible, which is why the test uses this bid.
    #[test]
    fn a_buyer_fee_rounds_up_when_the_exact_product_falls_below_the_midpoint() {
        let bid = Money::from_minor(6_003, USD);
        let buyer_rate = Decimal::new(5, 2); // 5% on the buyer.

        assert_eq!(
            bid.fee_at_rate(buyer_rate).unwrap().minor(),
            301,
            "5% of $60.03 is 300.15¢ — the fee rule takes a fee UP, not to the nearer cent"
        );
    }

    /// The seller side of the same rule, where the fee and the net are one split: the fee rounds up
    /// and the net is whatever is left, so no cent is created or destroyed by the round-up.
    #[test]
    fn a_seller_fee_rounds_up_and_the_net_is_the_bid_minus_that_fee() {
        let bid = Money::from_minor(6_003, USD);
        let seller_rate = Decimal::new(10, 2); // 10% on the seller.
        let (seller_fee, seller_net) = bid.split_rate(seller_rate).unwrap();

        // 10% of $60.03 is exactly 600.3¢ — again a fraction below the midpoint.
        assert_eq!(seller_fee.minor(), 601, "the seller fee rounds up");
        assert_eq!(
            seller_net.minor(),
            5_402,
            "the net is the bid minus the rounded-up fee, never a separately rounded product"
        );
        assert_eq!(
            seller_fee.checked_add(seller_net).unwrap(),
            bid,
            "fee + net must reconstruct the bid exactly"
        );
    }

    /// The fee rule's usual justification — "the two fees plus the net reconstruct the charge
    /// exactly" — at the numbers the rule produces.
    ///
    /// The sum survives *any* rounding convention here, because [`Money::split_rate`] derives the
    /// net by subtraction. So reconciliation is not what the round-up buys; it is what the
    /// round-up must not break. What this pins is that the charge is built from the rounded-UP
    /// buyer fee and the net from the rounded-UP seller fee, and that those three still close.
    #[test]
    fn the_two_fees_plus_the_net_reconstruct_the_charge_exactly() {
        let bid = Money::from_minor(6_003, USD);
        let buyer_fee = bid.fee_at_rate(Decimal::new(5, 2)).unwrap();
        let charged = bid.checked_add(buyer_fee).unwrap();
        let (seller_fee, seller_net) = bid.split_rate(Decimal::new(10, 2)).unwrap();

        assert_eq!(charged.minor(), 6_304, "$60.03 + a 301¢ buyer fee");
        assert_eq!(
            seller_net
                .checked_add(buyer_fee)
                .unwrap()
                .checked_add(seller_fee)
                .unwrap(),
            charged,
            "net + buyer fee + seller fee must equal what the buyer was charged"
        );
    }

    /// Round-up is not "add a cent".
    ///
    /// A product that is already a whole number of cents comes back unchanged, or every round $60
    /// sale would over-charge by one — the failure a naive ceiling introduces while fixing this
    /// one. Passes under both conventions today; it is here so the fix cannot overshoot.
    #[test]
    fn rounding_up_a_whole_cent_product_adds_no_phantom_cent() {
        let whole = Money::from_minor(6_000, USD);
        assert_eq!(whole.fee_at_rate(Decimal::new(5, 2)).unwrap().minor(), 300);
        assert_eq!(whole.fee_at_rate(Decimal::new(10, 2)).unwrap().minor(), 600);

        // Whole because of the amount rather than the rate: 5% of $60.20 is exactly 301¢.
        let awkward = Money::from_minor(6_020, USD);
        assert_eq!(
            awkward.fee_at_rate(Decimal::new(5, 2)).unwrap().minor(),
            301
        );
    }

    /// The two rate rules are different rules, on one line each.
    ///
    /// §2.6 governs a fee and rounds up; §2.7's increment is ruled only in shape — a percentage
    /// with a floor — and rounds to the nearer cent. `apply_rate` therefore has no default: this
    /// pins that the strategy a caller names is the strategy it gets, so re-merging the two into
    /// one shared convention cannot happen quietly.
    #[test]
    fn the_fee_rule_and_the_unruled_rate_disagree_on_the_same_input() {
        let amount = Money::from_minor(6_003, USD);
        let rate = Decimal::new(5, 2); // 5% of $60.03 is exactly 300.15¢.

        assert_eq!(
            amount.fee_at_rate(rate).unwrap().minor(),
            301,
            "a fee rounds up"
        );
        assert_eq!(
            amount
                .apply_rate(rate, RoundingStrategy::MidpointAwayFromZero)
                .unwrap()
                .minor(),
            300,
            "the nearer cent, which is what the auction's increment asks for"
        );
    }

    #[test]
    fn comparison_is_the_auction_predicate() {
        // "Is this bid higher than the standing bid?" — the only comparison the product needs.
        let standing = Money::from_minor(9_500, USD);
        let higher = Money::from_minor(9_600, USD);
        assert!(higher.checked_gt(standing).unwrap());
        assert!(!standing.checked_gt(higher).unwrap());
        assert!(
            !standing.checked_gt(standing).unwrap(),
            "an equal bid does not outbid"
        );
    }

    #[test]
    fn serialises_with_integer_minor_units() {
        let json = serde_json::to_string(&Money::from_minor(1234, USD)).unwrap();
        assert_eq!(json, r#"{"minor":1234,"currency":"USD"}"#);
    }

    #[test]
    fn a_fee_refuses_negative_inputs_instead_of_quietly_favouring_the_platform() {
        // A ceiling on a negative amount rounds TOWARD zero, so a reversal would hand back a
        // cent less than was taken. Unreachable today, refused anyway: the first caller who can
        // reach it will be a refund path, and a one-cent gain there is invisible to review.
        let negative = Money::from_minor(-6_003, USD);
        assert!(negative.fee_at_rate(Decimal::new(10, 2)).is_err());
        assert!(
            Money::from_minor(6_003, USD)
                .fee_at_rate(Decimal::new(-10, 2))
                .is_err(),
            "a negative rate is not a discount, it is a mistake"
        );

        // The controls: the same call on positive inputs is the ordinary fee, and zero — which
        // is not negative — stays zero rather than being swept up by the guard.
        assert_eq!(
            Money::from_minor(6_003, USD)
                .fee_at_rate(Decimal::new(10, 2))
                .unwrap()
                .minor(),
            601
        );
        assert_eq!(
            Money::from_minor(0, USD)
                .fee_at_rate(Decimal::new(10, 2))
                .unwrap()
                .minor(),
            0
        );
    }
}
