//! Notices (spec 011 D3, D8): a person learns when an identity provider was connected to their
//! account, and every admin learns when the owner lifted the team's requirement without it.

use ever_one_db::PgConnection;
use ever_one_http_api::ApiResult;
use ever_one_mail_api::Message;

use crate::{Deps, db};

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html><body style="margin:0;background:#fafafa;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Arial,sans-serif;color:#0f172a">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0"><tr><td align="center" style="padding:40px 16px">
<table role="presentation" width="480" cellpadding="0" cellspacing="0" style="background:#ffffff;border:1px solid #e2e8f0;border-radius:10px">
<tr><td style="padding:32px">
<p style="margin:0 0 8px;font-size:20px;font-weight:600">{title}</p>
<p style="margin:0;font-size:14px;color:#475569">{body}</p>
</td></tr></table></td></tr></table></body></html>"#
    )
}

/// "`label` was connected to your account": the person can see and remove every link (I2).
pub(crate) fn connected(to: &str, team: &str, label: &str, manage: &str) -> Message {
    let (team_h, label_h) = (escape(team), escape(label));
    Message {
        to: to.to_owned(),
        subject: format!("{label} was connected to your Ever One account"),
        html: page(
            "A sign-in was connected to your account",
            &format!(
                "<strong>{label_h}</strong>, the single sign-on of <strong>{team_h}</strong>, can \
                 now sign you in to that team. It reaches that team only. If this was not you, \
                 remove it: <a href=\"{manage}\">{manage}</a>"
            ),
        ),
        text: format!(
            "{label}, the single sign-on of {team}, can now sign you in to that team (that team \
             only).\n\nIf this was not you, remove it: {manage}\n"
        ),
        tag: Some("sso-connected".to_owned()),
        ..Message::default()
    }
}

/// "The owner turned off single sign-on for `team`" (D8: loudly).
pub(crate) fn lifted(to: &str, team: &str) -> Message {
    let team_h = escape(team);
    Message {
        to: to.to_owned(),
        subject: format!("Single sign-on was turned off for {team}"),
        html: page(
            "Single sign-on was turned off",
            &format!(
                "The owner of <strong>{team_h}</strong> turned off the requirement to sign in with \
                 the team's identity provider, without signing in with it. Members can now sign in \
                 their usual way."
            ),
        ),
        text: format!(
            "The owner of {team} turned off the requirement to sign in with the team's identity \
             provider, without signing in with it. Members can now sign in their usual way.\n"
        ),
        tag: Some("sso-lifted".to_owned()),
        ..Message::default()
    }
}

/// Queues `message`, sealed, in the caller's transaction.
pub(crate) async fn queue(
    conn: &mut PgConnection,
    deps: &Deps,
    message: &Message,
) -> ApiResult<()> {
    let job = message.sealed_job(&deps.sealer)?;
    ever_one_db::enqueue_job(conn, &job).await.map_err(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_escaped_in_html_only() {
        let m = super::connected("a@b.co", "<Acme>", "Acme SSO", "https://x/account");
        assert!(m.html.contains("&lt;Acme&gt;"));
        assert!(m.text.contains("<Acme>"));
        assert!(
            super::lifted("a@b.co", "<Acme>")
                .html
                .contains("&lt;Acme&gt;")
        );
    }
}
