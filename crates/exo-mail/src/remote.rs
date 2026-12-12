//! What a body loads from the network, for the Images setting: finding it, so ⌘K Show Images is
//! offered, and loading the read receipts `Show all images` loads.

use std::sync::LazyLock;

use crate::{
    Render,
    dom::{self, NodeRef},
    net::{Done, Fetch},
    view::BASE_URL,
};

/// A CSS `url()` or `@import` that loads from the network.
static REMOTE_CSS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?i)(?:url\(|@import)\s*['"]?\s*(?:(?:exo-)?https?:|//)"#)
        .expect("valid regex")
});

/// Whether `url`, as a body names it, loads from the network: an absolute or protocol-relative
/// http(s) URL, or an already-rewritten `exo-http(s):` URL. (Relative ones resolve against a
/// domain that never resolves.)
pub(crate) fn is_remote(url: &str) -> bool {
    let url = url.trim_start().as_bytes();
    let starts = |prefix: &str| {
        url.len() >= prefix.len() && url[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    };
    starts("http:")
        || starts("https:")
        || starts("exo-http:")
        || starts("exo-https:")
        || starts("//")
}

/// Whether a `srcset` names a remote image.
pub(crate) fn srcset_is_remote(srcset: &str) -> bool {
    srcset.split(',').any(is_remote)
}

/// Whether anything under `root` loads from the network: an image, video poster or table
/// background, or a CSS image, font or stylesheet. The CSS ones are blocked too, so Show Images
/// is offered for them as well.
pub(crate) fn has_remote_content(root: &NodeRef) -> bool {
    dom::select_first(root, |node| {
        let attribute = |name: &str| dom::attr(node, name).unwrap_or_default();
        let svg_remote = dom::is_svg_image(node)
            && ["href", "xlink:href"]
                .iter()
                .any(|name| is_remote(&attribute(name)));
        svg_remote
            || ["src", "background", "poster"]
                .iter()
                .any(|name| is_remote(&attribute(name)))
            || srcset_is_remote(&attribute("srcset"))
            || REMOTE_CSS.is_match(&attribute("style"))
            || (dom::is(node, "style") && REMOTE_CSS.is_match(&dom::text_content(node)))
    })
    .is_some()
}

/// The read-receipt URLs in `render` that `Show all images` loads: resolved http(s) URLs,
/// excluding relative placeholders and off-limits hosts.
pub fn read_receipt_urls(render: &Render) -> Vec<String> {
    let base = url::Url::parse(BASE_URL).expect("the base URL parses");
    render
        .read_status_urls
        .iter()
        .filter_map(|url| {
            let url = base
                .join(url)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))?;
            let off_limits = url
                .host_str()
                .is_some_and(|host| crate::net::domain_matches(host, "superhuman.com"));
            (!off_limits && !url.as_str().starts_with(BASE_URL)).then(|| url.into())
        })
        .collect()
}

/// Loads `render`'s read receipts, as `Show all images` does each time a message is shown
/// expanded. What they answer is dropped.
pub fn load_read_receipts(render: &Render, fetch: &dyn Fetch) {
    for url in read_receipt_urls(render) {
        fetch.fetch(&url, Done::ignored(&url));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(html: &str) -> bool {
        has_remote_content(&dom::parse(html))
    }

    #[test]
    fn finds_what_loads_from_the_network() {
        assert!(
            is_remote("https://x.io/a.png")
                && is_remote(" HTTP://x.io")
                && is_remote("exo-https://x.io/a.png")
                && is_remote("EXO-HTTP://x.io/a.png")
                && is_remote("//x.io/a.png")
        );
        assert!(remote("<img src=\"exo-https://x.io/a.png\">"));
        assert!(remote(
            "<div style=\"background:url('exo-https://x.io/bg.png')\">x</div>"
        ));
        assert!(remote("<style>@import \"exo-http://x.io/a.css\";</style>"));
        assert!(
            !is_remote("cid:a@b")
                && !is_remote("data:image/gif;base64,R0lG")
                && !is_remote("a.png")
        );
        assert!(remote("<img src=\"https://x.io/a.png\">"));
        assert!(remote(
            "<svg><image href=\"https://x.io/a.png\"></image></svg>"
        ));
        assert!(remote(
            "<svg><feImage xlink:href=\"//x.io/a.png\"></feImage></svg>"
        ));
        assert!(!remote(
            "<svg><image href=\"data:image/png;base64,AA\"></image></svg>"
        ));
        assert!(remote(
            "<img src=\"cid:a\" srcset=\"cid:b 1x, https://x.io/b.png 2x\">"
        ));
        assert!(remote(
            "<table background=\"//x.io/bg.png\"><tr><td>x</td></tr></table>"
        ));
        assert!(remote(
            "<div style=\"background:url( 'https://x.io/bg.png' )\">x</div>"
        ));
        assert!(remote("<style>@import \"https://x.io/a.css\";</style>"));
        assert!(remote(
            "<style>@font-face { src: url(https://x.io/f.woff) }</style>"
        ));
        assert!(!remote(
            "<img src=\"cid:a\"><div style=\"background:url(data:image/png;base64,iVBO)\">x</div>"
        ));
        assert!(
            !remote("<p>See https://x.io/a.png</p>"),
            "text isn't loaded"
        );
    }

    #[test]
    fn filters_read_receipt_urls_by_scheme_and_host() {
        let render = Render {
            read_status_urls: vec![
                "https://t.yesware.com/open.gif".into(),
                "https://r.superhuman.com/open.gif".into(),
                "https://r.superhuman.com./open.gif".into(),
                "https://superhuman.com/open.gif".into(),
                "https://notsuperhuman.com/open.gif".into(),
                "javascript:alert(1)".into(),
                "relative.gif".into(),
            ],
            ..Render::default()
        };
        assert_eq!(
            read_receipt_urls(&render),
            [
                "https://t.yesware.com/open.gif",
                "https://notsuperhuman.com/open.gif",
            ]
        );
    }
}
