//! First administrator of a privately enrolled node. A page at the home
//! alone can send the invitation. A single store step consumes it, records
//! the recovery hashes and creates the home session, or does none of these.

#[cfg(test)]
mod tests;

use crate::{
    Core, Decision, FirstClaim, Flow, Head, Person,
    floods::Counted,
    flow::Go,
    pages::{self, Code},
    text::sha256,
};

/// Construct the private, one-use invitation for an enrolled gateway.
/// The caller checks the binding. Keep this link off logs and command lines.
#[must_use]
pub fn claim_link(home: &str, invitation: &str) -> String {
    format!("https://{home}/.ever/claim#{invitation}")
}

fn codes(flow: &Flow) -> [String; 10] {
    std::array::from_fn(|i| {
        flow.random(&format!("first-admin-recovery-{i}"))
            .to_string()
    })
}

pub(crate) fn hashes(flow: &Flow) -> Go<FirstClaim> {
    let code = std::str::from_utf8(flow.body(180)?)
        .ok()
        .and_then(|form| form.strip_prefix("invite="))
        .ok_or(Code::BadRequest)?;
    if !(80..=160).contains(&code.len())
        || !code
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(Code::BadRequest.into());
    }
    Ok(FirstClaim {
        offer: sha256(code),
        recovery: codes(flow).map(|s| sha256(&s)),
    })
}

impl Core {
    pub(crate) fn first_claim(
        &mut self,
        flow: &Flow,
        head: &Head,
        fingerprint: &str,
    ) -> Go<Decision> {
        if head.host != self.settings.home
            || head.path != "/.ever/claim"
            || head.query.is_some()
            || head.all("upgrade").next().is_some()
        {
            return Err(Code::AppNotReady.into());
        }
        let request = flow.request_id();
        if head.method == "GET" {
            return Ok(Decision::Answer(pages::invitation(&request, fingerprint)));
        }
        if head.method != "POST"
            || head.one("origin") != Some(&self.origin(&head.host))
            || head
                .all("sec-fetch-site")
                .any(|site| site != Some("same-origin"))
            || head.one("content-type") != Some("application/x-www-form-urlencoded")
        {
            return Err(Code::OriginRefused.into());
        }
        self.count(flow, head, Counted::Claim)?;
        let policy = flow.policy.as_deref().ok_or(Code::AppNotReady)?;
        if flow.known == 0 || !policy.is_open(flow.now) || self.unreadable().is_some() {
            return Err(Code::AppNotReady.into());
        }
        let person = Person {
            id: flow.name("per_", "first-admin"),
            source: "local-admin".into(),
            ..Person::default()
        };
        let signed = self.signed_in(flow, policy, &person, None)?;
        let mut reply = if head.wants_a_page() {
            let list = codes(flow)
                .map(|code| format!("<li><code>{code}</code></li>"))
                .join("");
            pages::recovery_codes(
                &request,
                &format!(
                    "<p>You’re signed in as the first administrator. Save these ten codes somewhere private. They appear only once.</p><ol>{list}</ol><p>Bookmark the <a href=\"/.ever/recover\">recovery page</a> in case you lose access.</p><p>After saving your codes, return to the installer to check the gateway status.</p>"
                ),
            )
        } else {
            pages::json(200, &request, &serde_json::json!({"recovery":codes(flow)}))
        };
        reply.fields.extend(
            signed
                .fields
                .into_iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie")),
        );
        Ok(Decision::Answer(reply))
    }
}
