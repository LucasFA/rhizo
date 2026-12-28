//! Private repositories, with the access tokens in Nix's configuration.

use rhizo_cache::Client;
use rhizo_core::flake_ref::{self, Attrs};
use rhizo_core::json::{self, Json};

use crate::{BuildError, resolve};

fn text<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.get(key).and_then(Json::as_str)
}

fn host(attrs: &Attrs) -> Option<&str> {
    text(attrs, "host").or(match text(attrs, "type")? {
        "github" => Some("github.com"),
        "gitlab" => Some("gitlab.com"),
        "sourcehut" => Some("git.sr.ht"),
        _ => None,
    })
}

/// The `Authorization` for the repository that `attrs` names, if there is one.
pub fn authorization(attrs: &Attrs) -> Option<String> {
    choose(attrs, &resolve::setting("access-tokens")?)
}

/// From `host=token` or `host/owner=token`, the longest that fits.
fn choose(attrs: &Attrs, tokens: &str) -> Option<String> {
    let place = format!("{}/{}/{}", host(attrs)?, text(attrs, "owner")?, text(attrs, "repo")?);
    let fits =
        |key: &str| place.strip_prefix(key).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    let tokens = tokens.split_whitespace().filter_map(|word| word.split_once('='));
    // The last one counts, if a key is there twice.
    let (key, token) = tokens.filter(|(key, _)| fits(key)).max_by_key(|(key, _)| key.len())?;
    match (text(attrs, "type")?, token.split_once(':')) {
        ("github", _) => Some(format!("token {token}")),
        // GitLab takes both kinds in this header. Nix has another for `PAT`,
        // which a redirect could take to another server.
        ("gitlab", Some(("OAuth2" | "PAT", token))) => Some(format!("Bearer {token}")),
        ("gitlab", _) => {
            eprintln!("rhizo: the access token for {key} should start with 'PAT:' or 'OAuth2:'");
            None
        }
        _ => Some(format!("Bearer {token}")),
    }
}

/// The commit of a branch or tag, for those who show it only with a token.
pub fn revision(attrs: &Attrs, authorization: &str) -> Result<Option<String>, BuildError> {
    let Some(url) = question(attrs) else { return Ok(None) };
    let missing = || BuildError::Host(format!("there is no {url}, or the access token is not for it"));
    let body = Client::default().get_with(&url, Some(authorization))?.ok_or_else(missing)?;
    let answer = json::parse(&std::io::read_to_string(body)?);
    let commit = answer.ok().and_then(|a| commit_in(&a).map(str::to_owned));
    commit.map(Some).ok_or_else(|| BuildError::Host(format!("{url} names no commit")))
}

fn question(attrs: &Attrs) -> Option<String> {
    let path = |key: &str| text(attrs, key).map(|s| flake_ref::encode(s, ""));
    let (host, owner, repo) = (host(attrs)?, path("owner")?, path("repo")?);
    let name = path("ref").unwrap_or_else(|| "HEAD".into());
    match text(attrs, "type")? {
        "github" => Some(format!("{}/repos/{owner}/{repo}/commits/{name}", github_api(host))),
        "gitlab" => {
            // It may be there as `a%2Fb` already.
            let owner = owner.replace("%252F", "%2F").replace("%252f", "%2F");
            let project = format!("https://{host}/api/v4/projects/{owner}%2F{repo}");
            Some(format!("{project}/repository/commits?per_page=1&ref_name={name}"))
        }
        _ => None,
    }
}

/// GitHub gives an object, GitLab a list of commits with the newest first.
fn commit_in(answer: &Json) -> Option<&str> {
    let commit = answer.get("sha").or_else(|| answer.as_array()?.first()?.get("id"));
    commit?.as_str().filter(|rev| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn github_api(host: &str) -> String {
    if host == "github.com" { "https://api.github.com".into() } else { format!("https://{host}/api/v3") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(reference: &str) -> Attrs {
        flake_ref::parse(reference, true).unwrap()
    }

    #[test]
    fn the_longest_that_fits() {
        let tokens = "github.com=all github.com/o=owner github.com/o/r=repo gitlab.com=PAT:p gl.example=OAuth2:q \
                      git.sr.ht=s junk github.com/o/r=again gitlab.com/bare=t";
        for (reference, want) in [
            ("github:x/r", Some("token all")),
            ("github:ox/r", Some("token all")),
            ("github:o/x", Some("token owner")),
            ("github:o/r/branch", Some("token again")),
            ("github:o/r?host=other.example", None),
            ("gitlab:o/r", Some("Bearer p")),
            ("gitlab:o/r?host=gl.example", Some("Bearer q")),
            ("gitlab:bare/r", None),
            ("sourcehut:~o/r", Some("Bearer s")),
            ("git+https://github.com/o/r", None),
        ] {
            assert_eq!(choose(&attrs(reference), tokens).as_deref(), want, "{reference}");
        }
        assert_eq!(choose(&attrs("github:o/r"), ""), None);
    }

    #[test]
    fn commits() {
        let ask = |reference: &str| question(&attrs(reference)).unwrap();
        assert_eq!(ask("github:o/r"), "https://api.github.com/repos/o/r/commits/HEAD");
        assert_eq!(ask("github:o/r/a?host=gh.example"), "https://gh.example/api/v3/repos/o/r/commits/a");
        assert_eq!(
            ask("gitlab:o%2Fgroup/r"),
            "https://gitlab.com/api/v4/projects/o%2Fgroup%2Fr/repository/commits?per_page=1&ref_name=HEAD"
        );
        let rev = "11707dc2f618dd54ca8739b309ec4fc024de578b";
        for text in [format!("{{\"sha\":\"{rev}\",\"commit\":{{}}}}"), format!("[{{\"id\":\"{rev}\"}}]")] {
            assert_eq!(commit_in(&json::parse(&text).unwrap()), Some(rev));
        }
        for text in ["[]", "{}", "[{\"id\":null}]", "{\"sha\":\"--upload-pack=x\"}"] {
            assert_eq!(commit_in(&json::parse(text).unwrap()), None, "{text}");
        }
    }
}
