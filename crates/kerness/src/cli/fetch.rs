//! Harnesses by address: what one person shares and another runs is a link.
//!
//! The file is read like any other, and nothing is kept of it. It may be a
//! different one tomorrow, so what it asks for is never granted beforehand: see
//! [`settle_trust`](super::run::settle_trust).

use std::io::Read as _;
use std::time::Duration;

use crate::gameplan::{load_gameplan, GameplanConfig};
use crate::http::{agent, cause};

/// How long the file may take to arrive.
const PATIENCE: Duration = Duration::from_secs(30);

/// Bytes a harness file has at most. What is longer is something else.
const LARGEST: u64 = 1 << 20;

/// Load the harness *name*: a built-in one, a file, or the address of one.
pub(super) fn load(name: &str) -> Result<GameplanConfig, String> {
    let fetched = is_address(name).then(|| fetch(name)).transpose()?;
    load_gameplan(fetched.as_deref().unwrap_or(name)).map_err(|error| error.to_string())
}

fn is_address(name: &str) -> bool {
    let scheme = name.split_once("://").map(|(scheme, _)| scheme);
    scheme.is_some_and(|scheme| {
        ["https", "http"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

fn fetch(address: &str) -> Result<String, String> {
    let address = the_file_itself(address);
    let url = ureq::get(&address).request_url();
    let url = url.map_err(|error| format!("This is not an address. {error}"))?;
    // Without what else an address can hold, which may be a key.
    let place = format!("{}://{}{}", url.scheme(), url.host(), url.path());
    let here = ["localhost", "127.0.0.1", "[::1]"].contains(&url.host());
    if url.scheme() != "https" && !here {
        return Err(format!(
            "Nothing was asked of {place}: without https, anybody on the way could change what \
             the harness says. Use its address with https."
        ));
    }
    let response = asking(&address, here).get(&address).call();
    let response = response.map_err(|error| match error {
        ureq::Error::Status(status, _) => {
            format!("There is no harness to be had at {place}: the answer was {status}.")
        }
        ureq::Error::Transport(error) => format!("Cannot get {place}: {}", cause(&error)),
    })?;
    if response.content_type() == "text/html" {
        return Err(format!(
            "{place} is a web page. Use the address of the harness file itself."
        ));
    }
    let mut bytes = Vec::new();
    let mut body = response.into_reader().take(LARGEST + 1);
    body.read_to_end(&mut bytes)
        .map_err(|error| format!("Cannot get {place}: {error}"))?;
    let text = String::from_utf8(bytes).ok();
    let text = text.filter(|text| text.len() as u64 <= LARGEST);
    let text = text.ok_or_else(|| {
        format!("{place} is not a harness file: that would be text, and shorter than a megabyte.")
    })?;
    // A line break is what tells a harness from the name of one.
    Ok(format!("{}\n", text.trim_end()))
}

/// What a file at *address* is asked for with. *here* is whether that is on this
/// machine: any other place may not lead to one that is not protected.
fn asking(address: &str, here: bool) -> ureq::Agent {
    let agent = agent(address).timeout(PATIENCE);
    agent.https_only(!here).build()
}

/// The address of the file, where *address* is the page GitHub shows it on: that
/// is the one people have in front of them, and pass on.
fn the_file_itself(address: &str) -> String {
    let page = address.split(['?', '#']).next().unwrap_or(address);
    let parts: Vec<&str> = page.split('/').collect();
    match parts.as_slice() {
        ["https:", "", "github.com", owner, repository, "blob" | "raw", path @ ..] => format!(
            "https://raw.githubusercontent.com/{owner}/{repository}/{}",
            path.join("/")
        ),
        ["https:", "", "gist.github.com", _owner, _gist] => format!("{page}/raw"),
        _ => address.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_of_a_file_leads_to_the_file() {
        for (page, file) in [
            (
                "https://github.com/someone/things/blob/main/deep/incident.md?plain=1#L3",
                "https://raw.githubusercontent.com/someone/things/main/deep/incident.md",
            ),
            (
                "https://gist.github.com/someone/0123abc",
                "https://gist.github.com/someone/0123abc/raw",
            ),
            (
                "https://example.com/x.md?key=1",
                "https://example.com/x.md?key=1",
            ),
        ] {
            assert_eq!(the_file_itself(page), file);
        }
    }

    #[test]
    fn nothing_is_asked_of_an_address_anybody_on_the_way_could_answer_for() {
        // The second one is called localhost and is not: that is its user.
        for address in [
            "http://harness.invalid/x.md?key=secret",
            "HTTP://localhost:pw@harness.invalid/x.md",
        ] {
            assert!(is_address(address));
            let refused = fetch(address).expect_err("not over plain http");
            assert!(refused.contains("Nothing was asked of http://harness.invalid/x.md:"));
            assert!(!refused.contains("secret"), "{refused}");
        }
        assert!(!is_address("./http/x.md") && !is_address("debate"));

        // Nor where such an address is only what a protected one leads to.
        let elsewhere = "http://harness.invalid/x.md";
        let refused = asking("https://harness.invalid/x.md", false).get(elsewhere);
        let refused = refused.call().expect_err("not over plain http");
        assert_eq!(refused.kind(), ureq::ErrorKind::InsecureRequestHttpsOnly);
    }
}
