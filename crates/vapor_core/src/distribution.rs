//! Publication boundary for Steam-distributed content.

/// Require the explicit Vapor job context used for Steam publishing.
///
/// Artifact builds are ordinary local work and do not call this gate. Steam
/// credentials must still be scoped to the hosted job; environment checks are
/// not an auth boundary against a machine owner who can set process variables.
pub fn require_steam_publication_job(operation: &str) -> Result<(), String> {
    let is_github_actions =
        std::env::var("GITHUB_ACTIONS").is_ok_and(|value| value.eq_ignore_ascii_case("true"));
    let is_ci =
        std::env::var("CI").is_ok_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    let job_marker = std::env::var("VAPOR_DISTRIBUTION_JOB").ok();

    if is_designated_steam_publication_job(is_ci, is_github_actions, job_marker.as_deref()) {
        Ok(())
    } else {
        Err(format!(
            "{operation} is restricted to Vapor's designated GitHub Actions Steam publishing job"
        ))
    }
}

fn is_designated_steam_publication_job(
    is_ci: bool,
    is_github_actions: bool,
    job_marker: Option<&str>,
) -> bool {
    is_ci && is_github_actions && job_marker == Some("steam-release-v1")
}

#[cfg(test)]
mod tests {
    use super::is_designated_steam_publication_job;

    #[test]
    fn steam_publication_requires_the_designated_hosted_job() {
        assert!(is_designated_steam_publication_job(
            true,
            true,
            Some("steam-release-v1")
        ));
        assert!(!is_designated_steam_publication_job(true, true, None));
        assert!(!is_designated_steam_publication_job(
            false,
            false,
            Some("steam-release-v1")
        ));
    }
}
