//! The invitation email.

use ever_one_mail_api::Message;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The invitation message (HTML + text).
pub(crate) fn invitation(to: &str, team: &str, inviter: &str, role: &str, link: &str) -> Message {
    let (team_h, inviter_h, role_h) = (escape(team), escape(inviter), escape(role));
    let html = format!(
        r#"<!doctype html><html><body style="margin:0;background:#fafafa;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Arial,sans-serif;color:#0f172a">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0"><tr><td align="center" style="padding:40px 16px">
<table role="presentation" width="480" cellpadding="0" cellspacing="0" style="background:#ffffff;border:1px solid #e2e8f0;border-radius:10px">
<tr><td style="padding:32px">
<p style="margin:0 0 8px;font-size:20px;font-weight:600">Join {team_h} on Ever One</p>
<p style="margin:0 0 24px;font-size:14px;color:#475569">{inviter_h} invited you to join <strong>{team_h}</strong> as {role_h}. The invitation expires in 7 days.</p>
<a href="{link}" style="display:inline-block;background:#000000;color:#ffffff;text-decoration:none;font-size:14px;font-weight:500;padding:10px 18px;border-radius:6px">Accept invitation</a>
<p style="margin:24px 0 0;font-size:12px;color:#94a3b8">If you were not expecting this, you can ignore this email.</p>
</td></tr></table></td></tr></table></body></html>"#
    );
    let text = format!(
        "{inviter} invited you to join {team} on Ever One as {role}.\n\nAccept the invitation (expires in 7 days):\n{link}\n\nIf you were not expecting this, you can ignore this email.\n"
    );
    Message {
        to: to.to_owned(),
        subject: format!("{inviter} invited you to {team} on Ever One"),
        html,
        text,
        tag: Some("invitation".to_owned()),
        ..Message::default()
    }
}

/// "The owner turned off the sign-in requirement of `team`" (spec 011 D8: loudly).
pub(crate) fn requirement_lifted(to: &str, team: &str) -> Message {
    let team_h = escape(team);
    let html = format!(
        r#"<!doctype html><html><body style="margin:0;background:#fafafa;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Arial,sans-serif;color:#0f172a">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0"><tr><td align="center" style="padding:40px 16px">
<table role="presentation" width="480" cellpadding="0" cellspacing="0" style="background:#ffffff;border:1px solid #e2e8f0;border-radius:10px">
<tr><td style="padding:32px">
<p style="margin:0 0 8px;font-size:20px;font-weight:600">A sign-in requirement was turned off</p>
<p style="margin:0;font-size:14px;color:#475569">The owner of <strong>{team_h}</strong> turned off the team's required sign-in method, without signing in with it. Members can now sign in their usual way.</p>
</td></tr></table></td></tr></table></body></html>"#
    );
    let text = format!(
        "The owner of {team} turned off the team's required sign-in method, without signing in with it. Members can now sign in their usual way.\n"
    );
    Message {
        to: to.to_owned(),
        subject: format!("The sign-in requirement was turned off for {team}"),
        html,
        text,
        tag: Some("sign-in-requirement-lifted".to_owned()),
        ..Message::default()
    }
}

#[cfg(test)]
mod tests {
    use super::invitation;

    #[test]
    fn names_are_escaped_in_html_only() {
        let m = invitation("a@b.co", "<Acme>", "Ana", "member", "https://x/invite/t");
        assert!(m.html.contains("&lt;Acme&gt;"));
        assert!(m.text.contains("<Acme>"));
        assert!(m.html.contains("https://x/invite/t"));
    }
}
