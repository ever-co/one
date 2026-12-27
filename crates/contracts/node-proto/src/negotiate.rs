//! Version negotiation: the agent lists the versions it speaks in `hello`, One answers with the
//! one both speak in `welcome` (decision 13).

/// The highest version both ends speak, or `None` when they share none.
#[must_use]
pub fn negotiate(agent: &[u16], server: &[u16]) -> Option<u16> {
    agent.iter().copied().filter(|v| server.contains(v)).max()
}

#[cfg(test)]
mod tests {
    use super::negotiate;

    #[test]
    fn the_highest_shared_version_wins() {
        assert_eq!(negotiate(&[1], &[1]), Some(1));
        assert_eq!(negotiate(&[1, 2, 3], &[2, 1]), Some(2));
        assert_eq!(negotiate(&[3, 1], &[1, 2]), Some(1));
    }

    #[test]
    fn no_shared_version_is_refused() {
        assert_eq!(negotiate(&[2], &[1]), None);
        assert_eq!(negotiate(&[], &[1]), None);
        assert_eq!(negotiate(&[1], &[]), None);
    }
}
