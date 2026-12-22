//! The sign-in screen: the photo, a wordmark, a white card, and the round back button when there's
//! an account to go back to. The card has the tagline, "Sign in with Google", "Sign in with
//! Microsoft" and "Sign in with iCloud", a spinner while the browser is out, and the footer's
//! errors. For an account whose provider signed it out, the button says "Sign in as {email}", with
//! "Use another account→" under it.
//!
//! iCloud has no consent page, so its button turns the card into a form for the address and an
//! app-specific password, and an iCloud account that's signed out gets the form with its address
//! in it.
//!
//! The wordmark says "EXO".

use std::path::Path;

use egui::{
    Color32, CornerRadius, Key, Modifiers, Pos2, Rect, Sense, Shape, Stroke, Ui, pos2, vec2,
};
use exo_ui::{BoxShadow, Family, Font, KeyTooltip, Placement, TextStyle, motion};
use url::Url;

use crate::{chrome, photo::Photo, sign_in::SignIn};

/// The column is 570px wide, and the card is padded `0 37px`.
const WIDTH: f32 = 570.0;
const PADDING_X: f32 = 37.0;
/// The wordmark: white bold caps 12.5px tall, tracked out, in a 16px box 32px above the card.
const WORDMARK: TextStyle =
    TextStyle::new(Font::new(Family::SansEmail, 700), 17.5, 16.0).letter_spacing(3.0);
const WORDMARK_NUDGE: f32 = 2.0;
const WORDMARK_HEIGHT: f32 = 16.0;
const WORDMARK_GAP: f32 = 32.0;
/// The card: `#fafafa` at 98%, 4px corners, two soft shadows, `margin-bottom: 20px`. It's 320px
/// tall with two provider buttons and 72px more with a footer, plus [`BUTTON_PITCH`] for the third.
const CARD: Color32 = Color32::from_rgb(0xfa, 0xfa, 0xfa);
const CARD_OPACITY: f32 = 0.98;
const CARD_SHADOWS: [BoxShadow; 2] = [
    BoxShadow::new(
        [0.0, 15.0],
        20.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 10),
    ),
    BoxShadow::new(
        [0.0, 19.0],
        40.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 26),
    ),
];
const CARD_MARGIN_BOTTOM: f32 = 20.0;
/// The tagline: light 24px/32px, `top: 2px`, `rgba(0,0,0,.6)`, `margin-bottom: 4px`.
const PROMPT: TextStyle = TextStyle::new(Font::new(Family::Sans, 100), 24.0, 32.0);
const PROMPT_INK: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 153);
const PROMPT_NUDGE: f32 = 2.0;
/// The button: `#8797cd`, white bold 14px on a 50px line, `padding: 2px 20px`, 315px wide,
/// 52px tall, 4px corners, `top: 4px`. It grows 1% hovered and shrinks 5% pressed, and its two
/// shadows change with it (`transition: all .5s`).
const BUTTON: TextStyle = TextStyle::new(Font::new(Family::Sans, 700), 14.0, 50.0);
const BUTTON_FILL: Color32 = Color32::from_rgb(0x87, 0x97, 0xcd);
const BUTTON_SIZE: egui::Vec2 = egui::Vec2::new(315.0, 52.0);
const BUTTON_GAP: f32 = 12.0;
const BUTTON_PITCH: f32 = BUTTON_SIZE.y + BUTTON_GAP;
const BUTTON_TEXT_TOP: f32 = 2.0;
const BUTTON_NUDGE: f32 = 4.0;
const BUTTON_RADIUS: u8 = 4;
/// The spinner: a 60px ring with a 4px border whose right side is clear, turning once a
/// second, in `rgba(40,45,53,.3)`.
const SPINNER: f32 = 60.0;
const SPINNER_BORDER: f32 = 4.0;
const SPINNER_INK: Color32 = Color32::from_rgba_premultiplied(12, 14, 16, 77);
/// The footer: 14px/20px nudged down 3px, centered, `rgba(0,0,0,.7)`.
const FOOTER: TextStyle = TextStyle::new(Font::new(Family::Sans, 400), 14.0, 20.0);
const FOOTER_INK: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 179);
const FOOTER_NUDGE: f32 = 3.0;
/// Links are `#54acdc`, and the footer link's arrow is nudged `top: 1px; left: 3px`.
const LINK_INK: Color32 = Color32::from_rgb(0x54, 0xac, 0xdc);
const ARROW_NUDGE: egui::Vec2 = egui::Vec2::new(3.0, 1.0);
/// The iCloud form: two fields as wide as the button, 16px on a 24px line over a 1px rule in the
/// button's color while focused, 22px apart and 28px above the button, then an error and the links.
const FIELD: TextStyle = TextStyle::new(Font::new(Family::Sans, 400), 16.0, 24.0);
const FIELD_INK: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 204);
const FIELD_PLACEHOLDER: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 128);
const FIELD_RULE: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 38);
const FIELD_SELECTION: Color32 = Color32::from_rgba_premultiplied(48, 53, 72, 90);
const FIELD_GAP: f32 = 22.0;
const FIELD_PITCH: f32 = FIELD.line_height + 1.0 + FIELD_GAP;
const FIELDS_TO_BUTTON: f32 = 28.0;
const FORM_BUTTON_TOP: f32 = FIELD_PITCH + FIELD.line_height + 1.0 + FIELDS_TO_BUTTON;
const LINK_GAP: f32 = 8.0;
const ERROR_GAP: f32 = 16.0;
/// Apple's steps for making an app-specific password.
const APP_PASSWORD_HELP: &str = "https://support.apple.com/102654";
/// The back button is a 40px white circle at `top: 24px; left: 2rem`, with its 14px arrow black at
/// .3 (.5 hovered). It's `scale(1.05)` hovered and `scale(.9)` pressed, and its shadows change with
/// it (`transition: all .4s`).
const BACK: f32 = 40.0;
const BACK_TOP: f32 = 24.0;
const BACK_ICON: f32 = 14.0;
const BACK_SHADOWS: [BoxShadow; 3] = [
    BoxShadow::new(
        [0.0, 0.0],
        6.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 26),
    ),
    BoxShadow::new(
        [0.0, 2.0],
        6.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 38),
    ),
    BoxShadow::new(
        [0.0, 0.0],
        0.5,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 26),
    ),
];
const BACK_HOVER_SHADOW: BoxShadow = BoxShadow::new(
    [0.0, 2.0],
    10.0,
    0.0,
    Color32::from_rgba_premultiplied(0, 0, 0, 77),
);
const BACK_PRESS_SHADOWS: [BoxShadow; 2] = [
    BoxShadow::new(
        [0.0, 0.0],
        4.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 51),
    ),
    BoxShadow::new(
        [0.0, 1.0],
        2.0,
        0.0,
        Color32::from_rgba_premultiplied(0, 0, 0, 77),
    ),
];
/// Its tooltip's box sits this far right of the button, a 10px offset plus the tooltip's padding.
const BACK_TOOLTIP_GAP: f32 = 18.36;
/// The spinner gives way to the button after 30 s without an answer from the browser, though
/// the attempt goes on.
const LOADING_TIMEOUT: f64 = 30.0;

/// The screen's copy and the sign-in errors.
mod copy {
    /// The tagline, on one line (`ever made.` upright, like the rest).
    pub const PROMPT: &str = "The most productive email app ever made.";
    /// The wordmark: Exo's name.
    pub const WORDMARK: &str = "EXO";
    /// The provider buttons.
    pub const GOOGLE_BUTTON: &str = "Sign in with Google";
    pub const MICROSOFT_BUTTON: &str = "Sign in with Microsoft";
    pub const ICLOUD_BUTTON: &str = "Sign in with iCloud";
    /// The iCloud form's fields, button and link.
    pub const ICLOUD_ADDRESS: &str = "name@icloud.com";
    pub const ICLOUD_PASSWORD: &str = "App-specific password";
    pub const SIGN_IN: &str = "Sign in";
    pub const GET_PASSWORD: &str = "Get an app-specific password";
    /// The button for an account whose provider signed it out.
    pub fn sign_in_as(email: &str) -> String {
        format!("Sign in as {email}")
    }
    /// The footer's link to sign in another account, with its arrow drawn on its own.
    pub const ANOTHER_ACCOUNT: &str = "Use another account";
    pub const ARROW: &str = "→";
    /// The back button's tooltip: back to the account the screen came from,
    /// or to another that's still signed in.
    pub const BACK: &str = "Back";
    pub const BACK_TO_SIGNED_IN: &str = "Back to signed-in account";
    /// Any other failure.
    pub const FAILED: &str = "Sorry, something went wrong! Please try again later.";
    /// Consent given without every permission Exo asks for.
    pub const MISSING_SCOPES_GOOGLE: &str = "Please select all permissions when signing in with Google.\nExo requires these to manage your email.";
    pub const MISSING_SCOPES_MICROSOFT: &str = "Please select all permissions when signing in with Microsoft.\nExo requires these to manage your email.";
    /// The account has no mailbox on the chosen provider.
    pub const NO_MAILBOX_GOOGLE: &str =
        "This Google Account does not appear to have a Gmail mailbox.";
    pub const NO_MAILBOX_MICROSOFT: &str =
        "This Microsoft account does not appear to have an Outlook mailbox.";
    /// iCloud refused what the form has.
    pub const WRONG_PASSWORD: &str = "iCloud refused that address or password. Use an app-specific password, not your Apple Account password.";
    /// iCloud refused an address that isn't one Apple gives out.
    pub const WRONG_ADDRESS: &str = "iCloud refused that address or password. Use your iCloud Mail address, ending in @icloud.com, @me.com or @mac.com.";
    /// iCloud's mail server can't be reached.
    pub const ICLOUD_UNREACHABLE: &str =
        "iCloud Mail is not responding. Please check your connection and try again.";
    /// Microsoft tenant requires admin approval for Exo's registration.
    pub const ADMIN_CONSENT: &str =
        "Your organization requires an administrator to approve Exo before you can sign in.";
    /// Exo ships no Google OAuth client, so the user saves their own at `path`.
    pub fn no_client(path: &str) -> String {
        format!("Please save your Google OAuth client (Desktop app) as {path}.")
    }
    /// A broken Microsoft client override file at `path`.
    pub fn invalid_microsoft_client(path: &str) -> String {
        format!("Your Microsoft OAuth client at {path} could not be read.")
    }
}

/// Where the back button leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Back {
    /// The account the screen was opened from, when adding an account or
    /// switching to one Google signed out. Its tooltip says `Back`.
    Previous(String),
    /// Another account still signed in. Its tooltip says `Back to signed-in account`.
    SignedIn(String),
}

impl Back {
    /// The account it leads to.
    pub fn email(&self) -> &str {
        match self {
            Self::Previous(email) | Self::SignedIn(email) => email,
        }
    }

    fn tooltip(&self) -> &'static str {
        match self {
            Self::Previous(_) => copy::BACK,
            Self::SignedIn(_) => copy::BACK_TO_SIGNED_IN,
        }
    }
}

/// What the sign-in screen asks of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// This account signed in.
    SignedIn(String),
    /// The back button (or Escape), which shows this account.
    Back(String),
}

/// What's typed in the iCloud form.
#[derive(Default)]
struct ICloudForm {
    email: String,
    password: String,
    /// The field to give the keyboard to on the next frame.
    focus: Option<Field>,
}

/// A field of the iCloud form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Email,
    Password,
}

impl Field {
    fn id(self, ui: &Ui) -> egui::Id {
        ui.id().with(match self {
            Self::Email => "log-in-icloud-email",
            Self::Password => "log-in-icloud-password",
        })
    }
}

impl ICloudForm {
    /// The form for `email`, or an empty one, with the keyboard in the first empty field.
    fn new(email: String) -> Self {
        let mut form = Self {
            email,
            ..Self::default()
        };
        form.focus = form.missing();
        form
    }

    /// The first field with nothing in it.
    fn missing(&self) -> Option<Field> {
        if self.email.trim().is_empty() {
            Some(Field::Email)
        } else if self.password.trim().is_empty() {
            Some(Field::Password)
        } else {
            None
        }
    }

    /// Whether the address is one of Apple's, or a name alone, which stands for one.
    fn has_apple_address(&self) -> bool {
        self.email.trim().split_once('@').is_none_or(|(_, domain)| {
            ["icloud.com", "me.com", "mac.com"]
                .iter()
                .any(|apple| domain.eq_ignore_ascii_case(apple))
        })
    }

    /// Draws the fields and the button centered on `center` from `top`. Returns whether the
    /// button was clicked.
    fn show(&mut self, ui: &mut Ui, center: f32, top: f32) -> bool {
        let line = |row: f32| {
            Rect::from_min_size(
                pos2(center - BUTTON_SIZE.x / 2.0, top + row * FIELD_PITCH),
                vec2(BUTTON_SIZE.x, FIELD.line_height),
            )
        };
        for (field, row) in [(Field::Email, 0.0), (Field::Password, 1.0)] {
            let line = line(row);
            let (text, placeholder) = match field {
                Field::Email => (&mut self.email, copy::ICLOUD_ADDRESS),
                Field::Password => (&mut self.password, copy::ICLOUD_PASSWORD),
            };
            if text.is_empty() {
                FIELD.paint_line(ui.painter(), line.min, placeholder, FIELD_PLACEHOLDER, None);
            }
            let edit = match field {
                Field::Email => exo_ui::text_field,
                Field::Password => exo_ui::password_field,
            };
            let response = edit(
                ui,
                field.id(ui),
                text,
                line,
                &FIELD,
                FIELD_INK,
                FIELD_SELECTION,
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, true, placeholder)
            });
            ui.painter().rect_filled(
                Rect::from_min_size(line.left_bottom(), vec2(line.width(), 1.0)),
                0.0,
                if response.has_focus() {
                    BUTTON_FILL
                } else {
                    FIELD_RULE
                },
            );
        }
        let clicked = paint_button(
            ui,
            "log-in-icloud-submit",
            center,
            top + FORM_BUTTON_TOP - BUTTON_NUDGE,
            copy::SIGN_IN,
        );
        if let Some(field) = self.focus.take() {
            ui.memory_mut(|memory| memory.request_focus(field.id(ui)));
            ui.ctx().request_repaint();
        }
        clicked
    }
}

/// The sign-in screen.
pub struct LogIn {
    photo: Photo,
    /// When the spinner replaced the buttons.
    loading_since: Option<f64>,
    footer: Option<String>,
    /// The account whose provider signed it out, which the button signs in; offered as
    /// `login_hint` while `show_hint` is true (or on a re-attempt for the same provider).
    hint: Option<String>,
    /// The provider of the signed-out account when `show_hint` is true; cleared by "Use another
    /// account".
    hint_provider: Option<exo_auth::Provider>,
    /// "Use another account" hasn't been clicked.
    show_hint: bool,
    /// Which provider the in-flight or most recent sign-in used, for provider-specific error copy.
    last_provider: exo_auth::Provider,
    /// The iCloud form, while the card is one.
    icloud: Option<ICloudForm>,
    back: Option<Back>,
}

impl LogIn {
    /// The screen with the photo from `images`, showing `footer` (for example, that there's no
    /// OAuth client).
    pub(crate) fn new(ctx: &egui::Context, images: &Path, footer: Option<String>) -> Self {
        Self {
            photo: Photo::load(ctx, images.join("install-bg.jpg")),
            loading_since: None,
            footer,
            hint: None,
            hint_provider: None,
            show_hint: false,
            last_provider: exo_auth::Provider::Google,
            icloud: None,
            back: None,
        }
    }

    /// The screen for signing `email` in again on `provider`: `Sign in as {email}`, or the iCloud
    /// form with the address in it.
    pub(crate) fn with_hint(mut self, email: String, provider: exo_auth::Provider) -> Self {
        self.icloud =
            (provider == exo_auth::Provider::ICloud).then(|| ICloudForm::new(email.clone()));
        self.hint = Some(email);
        self.hint_provider = Some(provider);
        self.show_hint = true;
        self.last_provider = provider;
        self
    }

    /// The screen with a back button to `back`, if there's somewhere to go back to.
    pub(crate) fn with_back(mut self, back: Option<Back>) -> Self {
        self.back = back;
        self
    }

    /// The account the button signs in, while it says `Sign in as`.
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref().filter(|_| self.show_hint)
    }

    /// Whether the card is the iCloud form.
    pub fn is_icloud_form(&self) -> bool {
        self.icloud.is_some()
    }

    /// Where the back button leads, if there is one.
    pub fn back(&self) -> Option<&Back> {
        self.back.as_ref()
    }

    /// Blocks until the photo is decoded, so the screen is ready to draw.
    pub(crate) fn wait(&mut self) {
        self.photo.wait();
    }

    /// The footer's text, if it shows one.
    pub fn footer(&self) -> Option<&str> {
        self.footer.as_deref()
    }

    /// Whether the spinner is showing, which means a sign-in is waiting for the browser.
    pub fn is_loading(&self) -> bool {
        self.loading_since.is_some()
    }

    /// The photo is decoded. For screenshots and tests.
    pub fn is_idle(&self) -> bool {
        self.photo.is_loaded()
    }

    /// The screen failed to open the account that just signed in.
    pub(crate) fn fail(&mut self) {
        self.footer = Some(copy::FAILED.to_owned());
    }

    /// Draws a frame and handles its input. Returns what it asks of the app, if anything.
    pub(crate) fn show(&mut self, ui: &mut Ui, sign_in: &mut SignIn) -> Option<Outcome> {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|input| input.time);
        if let Some(outcome) = sign_in.poll() {
            self.loading_since = None;
            match outcome {
                Ok(account) => return Some(Outcome::SignedIn(account.key())),
                Err(error) => {
                    log::warn!("signing in: {error}");
                    self.footer = footer_for(&error, self.last_provider);
                    if let Some(form) = &mut self.icloud {
                        let refused = matches!(error, exo_auth::Error::WrongPassword);
                        if refused && !form.has_apple_address() {
                            // The password may be right, and Apple shows it only once.
                            self.footer = Some(copy::WRONG_ADDRESS.to_owned());
                            form.focus = Some(Field::Email);
                        } else {
                            if refused {
                                form.password.clear();
                            }
                            form.focus = Some(Field::Password);
                        }
                    }
                }
            }
        }
        if self
            .loading_since
            .is_some_and(|since| now - since >= LOADING_TIMEOUT)
        {
            self.loading_since = None;
        }
        // Enter signs in and Escape clicks the back button, or leaves the iCloud form for the
        // buttons it came from. Tab moves between the form's fields, and nothing without it.
        if self.icloud.is_some() && !self.is_loading() {
            exo_ui::tab_within(&ctx, &[Field::Email.id(ui), Field::Password.id(ui)]);
        }
        let (enter, mut escape) = ctx.input_mut(|input| {
            input.consume_key(Modifiers::NONE, Key::Tab);
            (
                input.consume_key(Modifiers::NONE, Key::Enter),
                input.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if escape && self.icloud.is_some() && (!self.show_hint || self.back.is_none()) {
            self.show_providers(sign_in);
            escape = false;
        }

        let window = ui.max_rect();
        let painter = ui.painter();
        // The photo is centered under the shell's two shades. One is 40% black fading to 4% over
        // the top 176px (gone by 216px), and the other 10% to 1% from the bottom.
        self.photo.paint(painter, window, |free| free / 2.0);
        painter.add(shade(window, true, 0.4, 0.04));
        painter.add(shade(window, false, 0.1, 0.01));

        // The column is centered in the page below the tab strip.
        let page = Rect::from_min_max(
            pos2(window.left(), window.top() + chrome::tab_bar_height(&ctx)),
            window.max,
        );
        let footer_lines = self
            .footer
            .as_deref()
            .map(|text| FOOTER.wrap(&ctx, text, WIDTH - 2.0 * PADDING_X))
            .unwrap_or_default();
        // The footer shows an error, else the link back to the default buttons.
        let single = self.hint().is_some();
        let form = self.icloud.is_some();
        let link = footer_lines.is_empty() && single && !form;
        let error_height = if footer_lines.is_empty() {
            0.0
        } else {
            footer_lines.len() as f32 * FOOTER.line_height + ERROR_GAP
        };
        let (card, actions) = match (form, single, !footer_lines.is_empty()) {
            (true, _, _) => (Card::icloud(error_height), FORM_BUTTON_TOP + BUTTON_SIZE.y),
            (false, true, _) => (Card::SINGLE, BUTTON_SIZE.y),
            (false, false, false) => (Card::DEFAULT, 2.0 * BUTTON_PITCH + BUTTON_SIZE.y),
            (false, false, true) => (
                Card::DEFAULT_WITH_FOOTER,
                2.0 * BUTTON_PITCH + BUTTON_SIZE.y,
            ),
        };
        let layout = Layout::new(page, &card, self.is_loading(), actions);
        let center = layout.card.center().x;

        let width = WORDMARK.width(&ctx, copy::WORDMARK) - WORDMARK.letter_spacing;
        WORDMARK.paint_line(
            painter,
            pos2(center - width / 2.0, layout.wordmark + WORDMARK_NUDGE),
            copy::WORDMARK,
            Color32::WHITE,
            None,
        );

        let card = painter.clone();
        for shadow in CARD_SHADOWS {
            shadow.paint(&card, layout.card, CornerRadius::same(4));
        }
        card.rect_filled(
            layout.card,
            CornerRadius::same(4),
            CARD.gamma_multiply(CARD_OPACITY),
        );
        let width = PROMPT.width(&ctx, copy::PROMPT);
        PROMPT.paint_line(
            painter,
            pos2(center - width / 2.0, layout.prompt + PROMPT_NUDGE),
            copy::PROMPT,
            PROMPT_INK,
            None,
        );

        let mut clicked: Option<exo_auth::Provider> = None;
        if let Some(since) = self.loading_since {
            let spinner = Rect::from_min_size(
                pos2(center - SPINNER / 2.0, layout.actions),
                vec2(SPINNER, SPINNER),
            );
            painter.add(spinner_ring(
                spinner,
                ((now - since).fract() * std::f64::consts::TAU) as f32,
                SPINNER_INK,
            ));
            ctx.request_repaint();
        } else if let Some(form) = &mut self.icloud {
            if form.show(ui, center, layout.actions) {
                clicked = Some(exo_auth::Provider::ICloud);
            }
            let top = layout.footer + FOOTER_NUDGE + error_height;
            if link_line(ui, "get-password", copy::GET_PASSWORD, center, top)
                && let Ok(url) = Url::parse(APP_PASSWORD_HELP)
            {
                sign_in.browse(&url);
            }
            let another = top + FOOTER.line_height + LINK_GAP;
            if link_line(
                ui,
                "another-account",
                copy::ANOTHER_ACCOUNT,
                center,
                another,
            ) {
                self.show_providers(sign_in);
            }
        } else if let Some(email) = self.hint() {
            let label = copy::sign_in_as(email);
            let provider = self.hint_provider.unwrap_or(exo_auth::Provider::Google);
            if paint_button(ui, "log-in-button", center, layout.actions, &label) {
                clicked = Some(provider);
            }
        } else {
            if paint_button(
                ui,
                "log-in-google",
                center,
                layout.actions,
                copy::GOOGLE_BUTTON,
            ) {
                clicked = Some(exo_auth::Provider::Google);
            }
            let second_top = layout.actions + BUTTON_PITCH;
            if paint_button(
                ui,
                "log-in-microsoft",
                center,
                second_top,
                copy::MICROSOFT_BUTTON,
            ) {
                clicked = Some(exo_auth::Provider::Microsoft);
            }
            if paint_button(
                ui,
                "log-in-icloud",
                center,
                second_top + BUTTON_PITCH,
                copy::ICLOUD_BUTTON,
            ) {
                clicked = Some(exo_auth::Provider::ICloud);
            }
        }
        for (i, line) in footer_lines.iter().enumerate() {
            let width = FOOTER.width(&ctx, line);
            FOOTER.paint_line(
                ui.painter(),
                pos2(
                    center - width / 2.0,
                    layout.footer + FOOTER_NUDGE + i as f32 * FOOTER.line_height,
                ),
                line,
                FOOTER_INK,
                None,
            );
        }
        if link
            && link_line(
                ui,
                "another-account",
                copy::ANOTHER_ACCOUNT,
                center,
                layout.footer + FOOTER_NUDGE,
            )
        {
            self.show_providers(sign_in);
        }
        let back = self
            .back
            .as_ref()
            .and_then(|back| back_button(ui, window, back).then(|| back.email().to_owned()));

        let backdrop = chrome::Backdrop::Photo;
        chrome::show(
            ui,
            chrome::Tab {
                title: "Exo",
                email: None,
                login_screen: true,
                account_color: None,
            },
            backdrop,
        );
        if let Some(email) = back.or_else(|| {
            self.back
                .as_ref()
                .filter(|_| escape)
                .map(|back| back.email().to_owned())
        }) {
            return Some(Outcome::Back(email));
        }
        // Enter works while the spinner shows too, starting over with the same provider.
        if let Some(provider) = clicked.or_else(|| {
            enter.then(|| {
                if self.is_loading() {
                    self.last_provider
                } else if self.icloud.is_some() {
                    exo_auth::Provider::ICloud
                } else {
                    self.hint_provider.unwrap_or(exo_auth::Provider::Google)
                }
            })
        }) {
            self.start(provider, &ctx, sign_in, now);
        }
        None
    }

    /// Brings back the default buttons, with no footer, as "Use another account" does.
    fn show_providers(&mut self, sign_in: &mut SignIn) {
        if self.icloud.take().is_some() {
            sign_in.abandon();
            self.loading_since = None;
            self.footer = None;
        }
        self.show_hint = false;
        self.hint_provider = None;
    }

    fn start(
        &mut self,
        provider: exo_auth::Provider,
        ctx: &egui::Context,
        sign_in: &mut SignIn,
        now: f64,
    ) {
        self.last_provider = provider;
        let started = if provider == exo_auth::Provider::ICloud {
            let Some(form) = &mut self.icloud else {
                self.icloud = Some(ICloudForm::new(String::new()));
                self.footer = None;
                ctx.request_repaint();
                return;
            };
            if let Some(missing) = form.missing() {
                form.focus = Some(missing);
                ctx.request_repaint();
                return;
            }
            sign_in.start_icloud(ctx, &form.email, &form.password)
        } else {
            sign_in.start_provider(provider, ctx, self.hint())
        };
        match started {
            Ok(()) => {
                self.footer = None;
                self.loading_since = Some(now);
            }
            Err(error) => {
                log::warn!("signing in: {error}");
                self.footer = footer_for(&error, provider);
            }
        }
    }
}

/// Paints one provider or `Sign in as` button centered on `center` at layout box `top` (painted
/// shifted down by [`BUTTON_NUDGE`]). Returns whether it was clicked.
fn paint_button(ui: &mut Ui, id_salt: &str, center: f32, top: f32, label: &str) -> bool {
    let ctx = ui.ctx().clone();
    // `transform: perspective(1px)` gives the button a layer, which Chromium puts on whole pixels.
    let button = exo_ui::pixel_snap(Rect::from_min_size(
        pos2(center - BUTTON_SIZE.x / 2.0, top + BUTTON_NUDGE),
        BUTTON_SIZE,
    ));
    let response = ui
        .interact(button, ui.id().with(id_salt), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hover = motion::transition(
        &ctx,
        response.id.with("hover"),
        response.hovered(),
        0.5,
        motion::CubicBezier::EASE,
    );
    let press = motion::transition(
        &ctx,
        response.id.with("press"),
        response.is_pointer_button_down_on(),
        0.5,
        motion::CubicBezier::EASE,
    );
    // `scale(1.01)` hovered, `scale(.95)` pressed (`:active` wins over `:hover`).
    let lerp = |from: f32, to: f32, t: f32| from + (to - from) * t;
    let scale = lerp(lerp(1.0, 1.01, hover), 0.95, press);
    let scaled = Rect::from_center_size(button.center(), button.size() * scale);
    // `0 14px 34px -10px rgba(0,0,0,.15)` twice. Hovered, both are `40px … .25`. Pressed, the
    // first is `20px … .35`.
    let lift = hover.max(press);
    let shadows = [
        (
            lerp(lerp(34.0, 40.0, hover), 20.0, press),
            lerp(lerp(0.15, 0.25, hover), 0.35, press),
        ),
        (lerp(34.0, 40.0, lift), lerp(0.15, 0.25, lift)),
    ];
    for (blur, alpha) in shadows {
        BoxShadow::new(
            [0.0, 14.0],
            blur,
            -10.0,
            Color32::from_black_alpha((alpha * 255.0).round() as u8),
        )
        .paint(ui.painter(), scaled, CornerRadius::same(BUTTON_RADIUS));
    }
    ui.painter()
        .rect_filled(scaled, CornerRadius::same(BUTTON_RADIUS), BUTTON_FILL);
    let width = BUTTON.width(&ctx, label);
    BUTTON.paint_line(
        ui.painter(),
        pos2(
            button.center().x - width / 2.0,
            button.top() + BUTTON_TEXT_TOP,
        ),
        label,
        Color32::WHITE,
        None,
    );
    response.clicked()
}

/// The card in one of its states: its height, and the prompt's, the button's, the spinner's and
/// the footer's top margins.
struct Card {
    height: f32,
    prompt: f32,
    button: f32,
    spinner: f32,
    footer: f32,
}

impl Card {
    /// The provider buttons.
    const DEFAULT: Self = Self {
        height: 320.0 + BUTTON_PITCH,
        prompt: 64.0,
        button: 40.0,
        spinner: 72.0,
        footer: 44.0,
    };
    /// The provider buttons and a footer.
    const DEFAULT_WITH_FOOTER: Self = Self {
        height: 392.0 + BUTTON_PITCH,
        prompt: 96.0,
        button: 32.0,
        spinner: 72.0,
        footer: 44.0,
    };
    /// One button, `Sign in as`, with the card's own height and margins.
    const SINGLE: Self = Self {
        height: 300.0,
        prompt: 88.0,
        button: 40.0,
        spinner: 40.0,
        footer: 40.0,
    };

    /// The iCloud form, with an error of `error_height` (its gap included) above the links.
    fn icloud(error_height: f32) -> Self {
        const LINKS: f32 = 2.0 * FOOTER.line_height + LINK_GAP;
        Self {
            height: 56.0
                + PROMPT.line_height
                + 40.0
                + FORM_BUTTON_TOP
                + BUTTON_SIZE.y
                + 28.0
                + error_height
                + LINKS
                + 40.0,
            prompt: 56.0,
            button: 40.0,
            spinner: 100.0,
            footer: 28.0,
        }
    }
}

/// Where each part of the column is, top to bottom.
struct Layout {
    wordmark: f32,
    card: Rect,
    prompt: f32,
    /// The button's or the spinner's top.
    actions: f32,
    footer: f32,
}

impl Layout {
    /// The column for `page`, centered in it, with its card in state `card` and `buttons` of
    /// height for the buttons or the form.
    fn new(page: Rect, card: &Card, loading: bool, buttons: f32) -> Self {
        let height = WORDMARK_HEIGHT + WORDMARK_GAP + card.height + CARD_MARGIN_BOTTOM;
        let top = page.center().y - height / 2.0;
        // The card (`position: relative; z-index: 1`) paints in a layer of its own, which
        // Chromium puts on a whole pixel when centering lands it on a half.
        let rect = exo_ui::pixel_snap(Rect::from_min_size(
            pos2(
                page.center().x - WIDTH / 2.0,
                top + WORDMARK_HEIGHT + WORDMARK_GAP,
            ),
            vec2(WIDTH, card.height),
        ));
        let prompt = rect.top() + card.prompt;
        let below_prompt = prompt + PROMPT.line_height;
        let actions = below_prompt + if loading { card.spinner } else { card.button };
        // The button's `top: 4px` moves only the button.
        let footer = actions
            + if loading {
                SPINNER
            } else {
                buttons + card.footer
            };
        Self {
            wordmark: top,
            card: rect,
            prompt,
            actions,
            footer,
        }
    }
}

/// What the footer says after `error` on startup (where no provider attempt has started yet).
pub(crate) fn footer(error: &exo_auth::Error) -> Option<String> {
    footer_for(error, exo_auth::Provider::Google)
}

/// What the footer says after `error` during a `provider` sign-in. It says nothing when the user
/// declined (including Microsoft's AADSTS65004), or when the browser never came back.
pub(crate) fn footer_for(error: &exo_auth::Error, provider: exo_auth::Provider) -> Option<String> {
    use exo_auth::{Error, Provider};
    Some(match error {
        // Declined consent shows no error (including Microsoft's AADSTS65004 user cancellation).
        Error::AccessDenied | Error::TimedOut | Error::ConsentRequired { code: 65004 } => {
            return None;
        }
        Error::ConsentRequired { .. } => copy::ADMIN_CONSENT.to_owned(),
        Error::MissingScopes(_) => match provider {
            Provider::Google => copy::MISSING_SCOPES_GOOGLE.to_owned(),
            Provider::Microsoft => copy::MISSING_SCOPES_MICROSOFT.to_owned(),
            Provider::ICloud => copy::FAILED.to_owned(),
        },
        Error::NoMailbox => match provider {
            Provider::Google => copy::NO_MAILBOX_GOOGLE.to_owned(),
            Provider::Microsoft => copy::NO_MAILBOX_MICROSOFT.to_owned(),
            Provider::ICloud => copy::FAILED.to_owned(),
        },
        Error::WrongPassword => copy::WRONG_PASSWORD.to_owned(),
        Error::ICloud(error) if error.is_network() => copy::ICLOUD_UNREACHABLE.to_owned(),
        Error::MissingClient { path, .. } => copy::no_client(&tilde(path)),
        Error::InvalidClient { provider, path, .. } => match provider {
            Provider::Microsoft => copy::invalid_microsoft_client(&tilde(path)),
            Provider::Google | Provider::ICloud => copy::no_client(&tilde(path)),
        },
        _ => copy::FAILED.to_owned(),
    })
}

/// `path` with the home folder written `~`.
fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `label` as a link with its arrow ("Use another account→"), centered on `center` with its line
/// box at `top`. Returns whether it was clicked.
fn link_line(ui: &Ui, id_salt: &str, label: &str, center: f32, top: f32) -> bool {
    let ctx = ui.ctx();
    let (text, arrow) = (FOOTER.width(ctx, label), FOOTER.width(ctx, copy::ARROW));
    let left = center - (text + arrow) / 2.0;
    let rect = Rect::from_min_size(
        pos2(left, top),
        vec2(text + arrow + ARROW_NUDGE.x, FOOTER.line_height),
    );
    let response = ui
        .interact(rect, ui.id().with(id_salt), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    FOOTER.paint_line(ui.painter(), pos2(left, top), label, LINK_INK, None);
    FOOTER.paint_line(
        ui.painter(),
        pos2(left + text, top) + ARROW_NUDGE,
        copy::ARROW,
        LINK_INK,
        None,
    );
    response.clicked()
}

/// The back button at the top left of `window`'s page, with its tooltip and
/// `esc` keycap to the right while hovered. Returns whether it was clicked.
fn back_button(ui: &Ui, window: Rect, back: &Back) -> bool {
    let ctx = ui.ctx();
    let rem = exo_ui::rem(window.width(), false);
    let rect = Rect::from_min_size(
        pos2(
            window.left() + 2.0 * rem,
            window.top() + chrome::tab_bar_height(ctx) + BACK_TOP,
        ),
        vec2(BACK, BACK),
    );
    let response = ui
        .interact(rect, ui.id().with("log-in-back"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hover = motion::transition(
        ctx,
        response.id.with("hover"),
        response.hovered(),
        0.4,
        motion::CubicBezier::EASE,
    );
    let press = motion::transition(
        ctx,
        response.id.with("press"),
        response.is_pointer_button_down_on(),
        0.4,
        motion::CubicBezier::EASE,
    );
    let lerp = |from: f32, to: f32, t: f32| from + (to - from) * t;
    // `:active` wins over `:hover`.
    let scaled = Rect::from_center_size(
        rect.center(),
        rect.size() * lerp(lerp(1.0, 1.05, hover), 0.9, press),
    );
    let radius = CornerRadius::same((scaled.width() / 2.0).round() as u8);
    // The shadows cross-fade between the states' lists.
    let (rest, hovered) = ((1.0 - hover) * (1.0 - press), hover * (1.0 - press));
    let painter = ui.painter();
    for (shadows, weight) in [
        (&BACK_SHADOWS[..], rest),
        (&[BACK_HOVER_SHADOW][..], hovered),
        (&BACK_PRESS_SHADOWS[..], press),
    ] {
        for shadow in shadows.iter().filter(|_| weight > 0.0) {
            shadow.with_opacity(weight).paint(painter, scaled, radius);
        }
    }
    painter.circle_filled(scaled.center(), scaled.width() / 2.0, Color32::WHITE);
    // The arrow scales with the button (the transform is on the button).
    let icon = Rect::from_center_size(
        scaled.center(),
        vec2(BACK_ICON, BACK_ICON) * scaled.width() / BACK,
    );
    let name = "legacy/DEPRECATED_backArrow";
    exo_ui::paint_icon(
        ui,
        name,
        exo_ui::icon_rect(ctx, name, icon),
        Color32::from_black_alpha(if response.hovered() { 128 } else { 77 }),
    );
    KeyTooltip {
        text: back.tooltip(),
        keys: &["esc"],
    }
    .show_flat_at(ui, &response, Placement::Right(BACK_TOOLTIP_GAP));
    response.clicked()
}

/// One of the shell's shades over the photo. It's black at `edge` opacity at the window's top (or
/// bottom, when `from_top` is false), at `inner` 176px in, and clear from 216px.
fn shade(window: Rect, from_top: bool, edge: f32, inner: f32) -> Shape {
    let black = |alpha: f32| Color32::from_black_alpha((alpha * 255.0).round() as u8);
    let mut mesh = egui::Mesh::default();
    for (i, (offset, alpha)) in [(0.0, edge), (176.0, inner), (216.0, 0.0)]
        .into_iter()
        .enumerate()
    {
        let y = if from_top {
            window.top() + offset
        } else {
            window.bottom() - offset
        };
        mesh.colored_vertex(pos2(window.left(), y), black(alpha));
        mesh.colored_vertex(pos2(window.right(), y), black(alpha));
        if i > 0 {
            let base = 2 * i as u32;
            mesh.add_triangle(base - 2, base, base + 1);
            mesh.add_triangle(base - 2, base + 1, base - 1);
        }
    }
    Shape::mesh(mesh)
}

/// The spinner's ring in `rect`, turned `turn` radians clockwise. It's a 4px border whose
/// right side (between the 45° corner joins) is transparent.
fn spinner_ring(rect: Rect, turn: f32, color: Color32) -> Shape {
    const POINTS: usize = 91;
    let radius = (SPINNER - SPINNER_BORDER) / 2.0;
    let (start, sweep) = (
        std::f32::consts::FRAC_PI_4 + turn,
        1.5 * std::f32::consts::PI,
    );
    let points: Vec<Pos2> = (0..POINTS)
        .map(|i| {
            let angle = start + sweep * i as f32 / (POINTS - 1) as f32;
            rect.center() + radius * vec2(angle.cos(), angle.sin())
        })
        .collect();
    Shape::line(points, Stroke::new(SPINNER_BORDER, color))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use exo_auth::{Error, Provider};

    use super::{copy, footer_for};

    #[test]
    fn invalid_client_footer_uses_provider_not_filename() {
        let custom = PathBuf::from("/tmp/my-custom-ms.json");
        let ms_error = Error::InvalidClient {
            provider: Provider::Microsoft,
            path: custom.clone(),
            reason: "bad json".into(),
        };
        assert_eq!(
            footer_for(&ms_error, Provider::Google),
            Some(copy::invalid_microsoft_client("/tmp/my-custom-ms.json")),
        );

        let google_error = Error::InvalidClient {
            provider: Provider::Google,
            path: custom,
            reason: "bad json".into(),
        };
        assert_eq!(
            footer_for(&google_error, Provider::Google),
            Some(copy::no_client("/tmp/my-custom-ms.json")),
        );
    }

    #[test]
    fn consent_required_footer_matches_admin_and_silent_cancel_codes() {
        assert_eq!(
            footer_for(&Error::ConsentRequired { code: 65004 }, Provider::Microsoft),
            None
        );
        for code in [65001, 90093, 90094] {
            assert_eq!(
                footer_for(&Error::ConsentRequired { code }, Provider::Microsoft),
                Some(copy::ADMIN_CONSENT.to_owned())
            );
        }
    }
}
