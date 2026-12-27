//! The sign-in email.

use ever_one_mail_api::Message;

/// The sign-in link message (HTML + text).
pub(crate) fn sign_in(to: &str, link: &str) -> Message {
    let html = format!(
        r#"<!doctype html><html><body style="margin:0;background:#fafafa;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Arial,sans-serif;color:#0f172a">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0"><tr><td align="center" style="padding:40px 16px">
<table role="presentation" width="480" cellpadding="0" cellspacing="0" style="background:#ffffff;border:1px solid #e2e8f0;border-radius:10px">
<tr><td style="padding:32px">
<p style="margin:0 0 8px;font-size:20px;font-weight:600">Sign in to Ever One</p>
<p style="margin:0 0 24px;font-size:14px;color:#475569">Click the button to sign in. The link works once and expires in 15 minutes.</p>
<a href="{link}" style="display:inline-block;background:#000000;color:#ffffff;text-decoration:none;font-size:14px;font-weight:500;padding:10px 18px;border-radius:6px">Sign in</a>
<p style="margin:24px 0 0;font-size:12px;color:#94a3b8">If you did not ask for this, you can ignore this email.</p>
</td></tr></table></td></tr></table></body></html>"#
    );
    let text = format!(
        "Sign in to Ever One\n\nOpen this link to sign in (it works once and expires in 15 minutes):\n{link}\n\nIf you did not ask for this, you can ignore this email.\n"
    );
    Message {
        to: to.to_owned(),
        subject: "Your Ever One sign-in link".to_owned(),
        html,
        text,
        tag: Some("sign-in".to_owned()),
        ..Message::default()
    }
}

#[cfg(test)]
mod tests {
    use super::sign_in;

    #[test]
    fn the_link_is_in_both_bodies() {
        let m = sign_in(
            "ana@example.com",
            "https://one-app.ever.co/auth/verify?token=abc",
        );
        assert!(m.html.contains("token=abc"));
        assert!(m.text.contains("token=abc"));
        assert_eq!(m.tag.as_deref(), Some("sign-in"));
    }
}
