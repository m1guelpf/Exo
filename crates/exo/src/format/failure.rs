//! What a failed send says, in the header and at send time, for the reasons Exo can tell from
//! the provider's answers.

use exo_auth::Provider;
use exo_store::SendFailure;

/// The text around the service's name, for each provider.
macro_rules! naming {
    ($provider:expr, $before:literal, $after:literal) => {
        match $provider {
            Provider::Google => concat!($before, "Gmail", $after),
            Provider::Microsoft => concat!($before, "Outlook", $after),
            Provider::ICloud => concat!($before, "iCloud", $after),
        }
    };
}

/// A failed send's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Information {
    /// The list row's date column and the message header's date slot.
    pub title: &'static str,
    /// The header's tooltip. `\n` breaks a line.
    pub description: &'static str,
    /// Where `Learn more` in the tooltip goes.
    pub doc_link: Option<&'static str>,
    /// The list row's status tooltip.
    pub notification: &'static str,
}

/// What a send that failed for `reason` says, naming `provider`'s mail.
pub fn information(reason: SendFailure, provider: Provider) -> Information {
    let google = provider == Provider::Google;
    let (title, description, doc_link, notification) = match reason {
        SendFailure::TooLarge => (
            "Send failed: too large",
            naming!(
                provider,
                "This message, including its attachments, is larger than ",
                "'s limit. Please click to edit and remove some attachments."
            ),
            google.then_some("https://support.google.com/mail/?p=MaxSizeError"),
            "Sorry! Message failed to send because it was too large",
        ),
        SendFailure::QuotaExceeded => (
            "Send failed: limit reached",
            naming!(
                provider,
                "You have reached the ",
                " limit for sending email. Please try again in a few hours."
            ),
            google.then_some("https://support.google.com/a/answer/166852?hl=en"),
            naming!(
                provider,
                "Sorry! Message failed to send as you have reached the ",
                " limit for sending email"
            ),
        ),
        SendFailure::LoggedOut => (
            naming!(provider, "Send failed: logged out of ", ""),
            naming!(
                provider,
                "Exo was logged out of ",
                ". Please click to edit and try again."
            ),
            None,
            naming!(
                provider,
                "Sorry! Message failed to send as you were logged out of ",
                ""
            ),
        ),
        SendFailure::InvalidRecipients => (
            "Send failed: invalid recipients",
            "Invalid recipients. Please click to edit the message and try again.",
            None,
            "Sorry! Message failed to send as some recipients were invalid",
        ),
        SendFailure::RateLimited => (
            "Send failed: rate limited",
            naming!(
                provider,
                "",
                " is temporarily limiting how fast you can send.\nPlease try again in a few minutes."
            ),
            None,
            naming!(
                provider,
                "Sorry! Message failed to send as ",
                " is temporarily limiting how fast you can send"
            ),
        ),
        SendFailure::Temporary => (
            "Send failed: temporary problem",
            naming!(
                provider,
                "",
                " had a temporary problem and could not send this message.\nPlease click to edit and try again."
            ),
            None,
            naming!(
                provider,
                "Sorry! Message failed to send because ",
                " had a temporary problem"
            ),
        ),
        SendFailure::Other => (
            "Send failed",
            "Please click to edit and try again.",
            None,
            "Sorry! Message failed to send",
        ),
    };
    Information {
        title,
        description,
        doc_link,
        notification,
    }
}

/// A collapsed failed message's date slot, which names fewer reasons than the header.
pub fn collapsed_title(reason: SendFailure, provider: Provider) -> &'static str {
    match reason {
        SendFailure::QuotaExceeded => "Send failed: limit reached",
        SendFailure::TooLarge => "Send failed: too large",
        SendFailure::LoggedOut => naming!(provider, "Send failed: logged out of ", ""),
        SendFailure::InvalidRecipients => "Send failed: invalid recipients",
        SendFailure::RateLimited | SendFailure::Temporary | SendFailure::Other => "Send failed",
    }
}

/// The `Sorry!` alert that shows when a send fails while its toast's observer runs. Logged out and
/// invalid recipients have their states but no alert, because only the failed draft shows them.
pub fn alert(reason: SendFailure, provider: Provider) -> Option<&'static str> {
    match reason {
        SendFailure::QuotaExceeded => Some(naming!(
            provider,
            "Sending failed. You have hit the ",
            " limit for sending email."
        )),
        SendFailure::TooLarge => Some("Message failed to send because it was too large."),
        SendFailure::LoggedOut | SendFailure::InvalidRecipients => None,
        SendFailure::RateLimited | SendFailure::Temporary | SendFailure::Other => {
            Some("Sending failed. Please check your connection and try again shortly.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exo_names_itself_in_a_logged_out_failure() {
        let logged_out = information(SendFailure::LoggedOut, Provider::Google);
        assert_eq!(logged_out.title, "Send failed: logged out of Gmail");
        assert_eq!(
            logged_out.description,
            "Exo was logged out of Gmail. Please click to edit and try again."
        );
        assert_eq!(
            alert(SendFailure::LoggedOut, Provider::Google),
            None,
            "the failed draft says it, not an alert"
        );
        assert_eq!(
            information(SendFailure::LoggedOut, Provider::Microsoft).title,
            "Send failed: logged out of Outlook"
        );
        assert_eq!(
            information(SendFailure::TooLarge, Provider::ICloud),
            Information {
                title: "Send failed: too large",
                description: "This message, including its attachments, is larger than iCloud's limit. Please click to edit and remove some attachments.",
                doc_link: None,
                notification: "Sorry! Message failed to send because it was too large",
            }
        );
    }

    #[test]
    fn a_collapsed_message_names_fewer_reasons() {
        assert_eq!(
            information(SendFailure::Temporary, Provider::Google).title,
            "Send failed: temporary problem"
        );
        assert_eq!(
            collapsed_title(SendFailure::Temporary, Provider::Google),
            "Send failed"
        );
        assert_eq!(
            collapsed_title(SendFailure::TooLarge, Provider::Google),
            information(SendFailure::TooLarge, Provider::Google).title
        );
    }
}
