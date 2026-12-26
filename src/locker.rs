// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use color_eyre::eyre::WrapErr;
use cosmic::app::{Core, Settings, Task};
use cosmic::cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity;
use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit};
use cosmic::iced::event::wayland::{OutputEvent, SessionLockEvent};
use cosmic::iced::futures::{self, SinkExt, StreamExt};
use cosmic::iced::platform_specific::shell::wayland::commands::session_lock::{
    destroy_lock_surface, lock, unlock,
};
use cosmic::iced::runtime::core::window::Id as SurfaceId;
use cosmic::iced::runtime::platform_specific::wayland::subsurface::SctkSubsurfaceSettings;
use cosmic::iced::{
    self, Alignment, Background, Border, Length, Point, Rectangle, Size, Subscription,
};
use cosmic::surface::action::LiveSettings;
use cosmic::{Element, executor, surface, theme, widget};
use cosmic_config::CosmicConfigEntry;
use cosmic_greeter_daemon::{TimeAppletConfig, UserData};
use std::any::TypeId;
use std::ffi::{CStr, CString};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs, process};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tracing::level_filters::LevelFilter;
use tracing::warn;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};
use wayland_client::Proxy;
use wayland_client::protocol::wl_output::WlOutput;

use crate::common::{self, Common, DEFAULT_MENU_ITEM_HEIGHT, MAX_WIDTH};
use crate::fl;
use crate::fprintd::{self, FingerprintEvent};

const PAM_PASSWORD_SERVICE: &str = "cosmic-greeter-password";
const PAM_FALLBACK_SERVICE: &str = "cosmic-greeter";

fn pam_service_name() -> &'static str {
    if std::path::Path::new("/etc/pam.d/cosmic-greeter-password").exists() {
        PAM_PASSWORD_SERVICE
    } else {
        PAM_FALLBACK_SERVICE
    }
}

/// Minimum time duration of a PAM attempt.
///
/// If a failed PAM attempt takes less time than this, wait out the rest of
/// this duration before retrying.
const PAM_MIN_ATTEMPT_DURATION: Duration = Duration::from_millis(500);

fn lockfile_opt() -> Option<PathBuf> {
    let runtime_dir = dirs::runtime_dir()?;
    let session_id = env::var("XDG_SESSION_ID").ok()?;
    Some(runtime_dir.join(format!("cosmic-greeter-{}.lock", session_id)))
}

pub fn main(user: pwd::Passwd) -> Result<(), Box<dyn std::error::Error>> {
    color_eyre::install().wrap_err("failed to install color_eyre error handler")?;

    let trace = tracing_subscriber::registry();
    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .from_env_lossy();

    #[cfg(feature = "systemd")]
    if let Ok(journald) = tracing_journald::layer() {
        trace
            .with(journald)
            .with(env_filter)
            .try_init()
            .wrap_err("failed to initialize logger")?;
    } else {
        trace
            .with(fmt::layer())
            .with(env_filter)
            .try_init()
            .wrap_err("failed to initialize logger")?;
        warn!("failed to connect to journald")
    }

    #[cfg(not(feature = "systemd"))]
    trace
        .with(fmt::layer())
        .with(env_filter)
        .try_init()
        .wrap_err("failed to initialize logger")?;

    crate::localize::localize();

    let mut user_data = UserData::from(user);
    // We are already the user at this point
    user_data.load_config_as_user();

    let flags = Flags {
        user_icon: user_data
            .icon_opt
            .take()
            .map(widget::image::Handle::from_bytes),
        user_data,
        lockfile_opt: lockfile_opt(),
        #[cfg(feature = "logind")]
        logind_available: crate::logind::is_available(),
        #[cfg(not(feature = "logind"))]
        logind_available: false,
    };

    let settings = Settings::default().no_main_window(true);

    cosmic::app::run::<App>(settings, flags)?;

    Ok(())
}

/// Convert PAM errors to user-friendly localized messages
fn pam_error_to_message(error: &pam_client::Error) -> String {
    use pam_client::ErrorCode;

    // Use the structured error code instead of string matching for reliability
    match error.code() {
        ErrorCode::AUTH_ERR | ErrorCode::CRED_INSUFFICIENT => {
            fl!("auth-error-credentials")
        }
        ErrorCode::PERM_DENIED => {
            fl!("auth-error-denied")
        }
        ErrorCode::MAXTRIES => {
            fl!("auth-error-maxtries")
        }
        ErrorCode::ACCT_EXPIRED | ErrorCode::USER_UNKNOWN => {
            fl!("auth-error-account")
        }
        _ => {
            // For any other error, show a generic message
            fl!("auth-error-default")
        }
    }
}

pub fn pam_thread(
    service: &'static str,
    username: String,
    conversation: Conversation,
) -> Result<(), pam_client::Error> {
    //TODO: send errors to GUI, restart process

    // Create PAM context
    let mut context = pam_client::Context::new(service, Some(&username), conversation)?;

    // Authenticate the user (ask for password, 2nd-factor token, etc.)
    tracing::info!("authenticate ({service})");
    context.authenticate(pam_client::Flag::NONE)?;

    // Validate the account (is not locked, expired, etc.)
    tracing::info!("acct_mgmt");
    context.acct_mgmt(pam_client::Flag::NONE)?;

    Ok(())
}

/// Validates account state (not locked/expired) after `fprintd` already
/// verified the user's biometric identity.
pub fn pam_acct_mgmt_only(
    service: &'static str,
    username: String,
    conversation: Conversation,
) -> Result<(), pam_client::Error> {
    let mut context = pam_client::Context::new(service, Some(&username), conversation)?;
    tracing::info!("acct_mgmt after fingerprint match ({service})");
    context.acct_mgmt(pam_client::Flag::NONE)?;
    Ok(())
}

pub struct Conversation {
    msg_tx: futures::channel::mpsc::Sender<cosmic::Action<Message>>,
    value_rx: mpsc::Receiver<String>,
}

impl Conversation {
    fn prompt_value(
        &mut self,
        prompt_c: &CStr,
        secret: bool,
    ) -> Result<CString, pam_client::ErrorCode> {
        let prompt = prompt_c.to_str().map_err(|err| {
            tracing::error!("failed to convert prompt to UTF-8: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })?;

        futures::executor::block_on(async {
            self.msg_tx
                .send(cosmic::Action::App(
                    common::Message::Prompt(prompt.to_string(), secret, Some(String::new())).into(),
                ))
                .await
        })
        .map_err(|err| {
            tracing::error!("failed to send prompt: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })?;

        let value = self.value_rx.blocking_recv().ok_or_else(|| {
            tracing::error!("failed to receive value: channel closed");
            pam_client::ErrorCode::CONV_ERR
        })?;

        CString::new(value).map_err(|err| {
            tracing::error!("failed to convert value to C string: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })
    }

    fn message(&mut self, prompt_c: &CStr) -> Result<(), pam_client::ErrorCode> {
        let prompt = prompt_c.to_str().map_err(|err| {
            tracing::error!("failed to convert prompt to UTF-8: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })?;

        futures::executor::block_on(async {
            self.msg_tx
                .send(cosmic::Action::App(
                    common::Message::Prompt(prompt.to_string(), false, None).into(),
                ))
                .await
        })
        .map_err(|err| {
            tracing::error!("failed to send prompt: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })
    }

    fn error_message(&mut self, prompt_c: &CStr) -> Result<(), pam_client::ErrorCode> {
        let prompt = prompt_c.to_str().map_err(|err| {
            tracing::error!("failed to convert prompt to UTF-8: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })?;

        futures::executor::block_on(async {
            self.msg_tx
                .send(cosmic::Action::App(Message::Error(prompt.to_string())))
                .await
        })
        .map_err(|err| {
            tracing::error!("failed to send error message: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })
    }
}

impl pam_client::ConversationHandler for Conversation {
    fn prompt_echo_on(&mut self, prompt_c: &CStr) -> Result<CString, pam_client::ErrorCode> {
        tracing::info!("prompt_echo_on {:?}", prompt_c);
        self.prompt_value(prompt_c, false)
    }
    fn prompt_echo_off(&mut self, prompt_c: &CStr) -> Result<CString, pam_client::ErrorCode> {
        tracing::info!("prompt_echo_off {:?}", prompt_c);
        self.prompt_value(prompt_c, true)
    }
    fn text_info(&mut self, prompt_c: &CStr) {
        tracing::info!("text_info {:?}", prompt_c);
        match self.message(prompt_c) {
            Ok(()) => (),
            Err(err) => {
                tracing::warn!("failed to send text_info: {:?}", err);
            }
        }
    }
    fn error_msg(&mut self, prompt_c: &CStr) {
        tracing::info!("error_msg {:?}", prompt_c);
        match self.error_message(prompt_c) {
            Ok(()) => (),
            Err(err) => {
                tracing::warn!("failed to send error_msg: {:?}", err);
            }
        }
    }
}

#[derive(Clone)]
pub struct Flags {
    user_data: UserData,
    user_icon: Option<widget::image::Handle>,
    lockfile_opt: Option<PathBuf>,
    logind_available: bool,
}

///TODO: this is custom code that should be better handled by libcosmic
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dropdown {
    Keyboard,
}

/// Messages that are used specifically by our [`App`].
#[derive(Clone, Debug)]
pub enum Message {
    None,
    Common(common::Message),
    OutputEvent(OutputEvent, WlOutput),
    SessionLockEvent(SessionLockEvent),
    Channel(mpsc::Sender<String>),
    BackgroundState(cosmic_bg_config::state::State),
    DropdownToggle(Dropdown),
    KeyboardLayout(usize),
    Inhibit(Arc<OwnedFd>),
    Submit(String),
    Surface(surface::Action<Message>),
    Suspend,
    TimeAppletConfig(TimeAppletConfig),
    Error(String),
    Fingerprint(FingerprintEvent),
    Lock,
    Unlock,
}

impl From<common::Message> for Message {
    fn from(message: common::Message) -> Self {
        Self::Common(message)
    }
}

#[derive(Clone, Debug)]
enum State {
    Locking,
    Locked {
        task_handle: cosmic::iced::task::Handle,
    },
    Unlocking,
    Unlocked,
}

impl Drop for State {
    fn drop(&mut self) {
        // Abort the locked task when the state is changed.
        if let Self::Locked { task_handle } = self {
            tracing::info!("dropping lockscreen tasks");
            task_handle.abort();
        }
    }
}

/// The [`App`] stores application-specific state.
pub struct App {
    common: Common<Message>,
    flags: Flags,
    state: State,
    dropdown_opt: Option<Dropdown>,
    inhibit_opt: Option<Arc<OwnedFd>>,
    value_tx_opt: Option<mpsc::Sender<String>>,
    authenticating: bool,
    fingerprint_event: Option<FingerprintEvent>,
    fp_cancel_tx: Option<watch::Sender<bool>>,
}

impl App {
    fn menu(&self, surface_id: SurfaceId) -> Element<'_, Message> {
        let window_width = self
            .common
            .window_size
            .get(&surface_id)
            .map(|s| s.width)
            .unwrap_or(MAX_WIDTH);
        let menu_width = if window_width > MAX_WIDTH {
            MAX_WIDTH
        } else {
            window_width
        };
        let left_element = {
            let military_time = self.flags.user_data.time_applet_config.military_time;
            let date_time_column = self.common.time.date_time_widget(military_time);

            let mut status_row = widget::row::with_capacity(2).padding(16.0).spacing(12.0);

            if let Some(network_icon) = self.common.network_icon_opt.as_ref() {
                status_row = status_row.push(network_icon.clone());
            }

            if let Some((power_icon, power_percent)) = &self.common.power_info_opt {
                status_row = status_row.push(
                    iced::widget::row![
                        power_icon.clone(),
                        widget::text(format!("{:.0}%", power_percent)),
                    ]
                    .align_y(Alignment::Center),
                );
            }

            //TODO: move code for custom dropdowns to libcosmic
            let menu_checklist = |label, value, message| {
                Element::from(
                    widget::menu::menu_button(vec![
                        if value {
                            widget::icon::from_name("object-select-symbolic")
                                .size(16)
                                .icon()
                                .width(Length::Fixed(16.0))
                                .into()
                        } else {
                            widget::space::horizontal()
                                .width(Length::Fixed(17.0))
                                .into()
                        },
                        widget::space::horizontal().width(Length::Fixed(8.0)).into(),
                        widget::text(label)
                            .align_x(iced::alignment::Horizontal::Left)
                            .into(),
                    ])
                    .on_press(message),
                )
            };
            let dropdown_menu = |items: Vec<_>| {
                let item_cnt = items.len();

                let items = widget::menu::menu_column::MenuColumn::with_children(items);
                let items = if item_cnt > 7 {
                    Element::from(
                        widget::scrollable(items)
                            .height(Length::Fixed(DEFAULT_MENU_ITEM_HEIGHT * 7.)),
                    )
                } else {
                    Element::from(items)
                };

                let menu: widget::Container<'_, Message, cosmic::prelude::Theme> =
                    widget::container(items)
                        .padding(1)
                        //TODO: move style to libcosmic
                        .class(theme::Container::custom(|theme| {
                            let cosmic = theme.cosmic();
                            let component = &cosmic.background(theme.transparent).component;
                            widget::container::Style {
                                icon_color: Some(component.on.into()),
                                text_color: Some(component.on.into()),
                                background: Some(Background::Color(component.base.into())),
                                border: Border {
                                    radius: 8.0.into(),
                                    width: 1.0,
                                    color: component.divider.into(),
                                },
                                ..Default::default()
                            }
                        }))
                        .width(Length::Fixed(240.0));

                if let Some(t) = self.common.rectangle_tracker.as_ref() {
                    Element::from(t.container((surface_id, true), menu))
                } else {
                    menu.into()
                }
            };

            let mut input_button = widget::popover(
                widget::container(
                    widget::button::custom(
                        widget::text(
                            self.common
                                .active_layouts
                                .get(self.common.current_keyboard_layout)
                                .map(|x| x.name())
                                .unwrap_or_default(),
                        )
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                        .height(16)
                        .center(),
                    )
                    .padding(12.0)
                    .on_press(Message::DropdownToggle(Dropdown::Keyboard)),
                )
                .max_width(80),
            )
            .position(widget::popover::Position::Bottom);
            if matches!(self.dropdown_opt, Some(Dropdown::Keyboard)) {
                let mut items = Vec::with_capacity(self.common.active_layouts.len());
                for (i, layout) in self.common.active_layouts.iter().enumerate() {
                    items.push(menu_checklist(
                        &layout.description,
                        i == self.common.current_keyboard_layout,
                        Message::KeyboardLayout(i),
                    ));
                }
                input_button = input_button.popup(dropdown_menu(items));
            }

            //TODO: implement these buttons
            let mut button_row = iced::widget::row![
                /*TODO: greeter accessibility options
                widget::button::custom(widget::icon::from_name(
                    "applications-accessibility-symbolic"
                ))
                .padding(12.0)
                .on_press(Message::None),
                */
                widget::tooltip(
                    widget::button::custom(widget::icon::from_name("input-keyboard-symbolic"))
                        .padding(12.0)
                        .on_press(Message::Common(common::Message::OnScreenKeyboard)),
                    widget::text(fl!("on-screen-keyboard")),
                    widget::tooltip::Position::Top,
                ),
                widget::tooltip(
                    input_button,
                    widget::text(fl!("keyboard-layout")),
                    widget::tooltip::Position::Top
                ),
            ];
            if cfg!(feature = "logind") && self.flags.logind_available {
                button_row = button_row.push(widget::tooltip(
                    widget::button::custom(widget::icon::from_name("system-suspend-symbolic"))
                        .padding(12.0)
                        .on_press(Message::Suspend),
                    widget::text(fl!("suspend")),
                    widget::tooltip::Position::Top,
                ));
            }
            let button_row = button_row.padding([16.0, 0.0, 0.0, 0.0]).spacing(8.0);

            widget::container(iced::widget::column![
                date_time_column,
                widget::divider::horizontal::default().width(Length::Fixed(menu_width / 2. - 16.)),
                status_row,
                widget::divider::horizontal::default().width(Length::Fixed(menu_width / 2. - 16.)),
                button_row,
            ])
            .align_x(Alignment::Start)
        };

        let right_element = {
            let mut column = widget::column::with_capacity(5)
                .spacing(12.0)
                .max_width(280.0);

            let military_time = self.flags.user_data.time_applet_config.military_time;
            let space_height = match military_time {
                true => 63.0,
                false => 10.0,
            };

            // Add top spacing for better visual appearance
            // Bottom of the password text input field should align with bottom of time widget
            column = column.push(widget::space::vertical().height(Length::Fixed(space_height)));

            // Display user icon or empty transparent box
            if let Some(icon_handle) = &self.flags.user_icon {
                column = column.push(
                    widget::container(
                        widget::image(icon_handle)
                            .width(Length::Fixed(78.0))
                            .height(Length::Fixed(78.0))
                            .content_fit(iced::ContentFit::Fill),
                    )
                    .padding(0.0)
                    .width(Length::Fill)
                    .height(Length::Fixed(78.0))
                    .align_x(Alignment::Center),
                );
            } else {
                // Empty transparent box for users without icons
                column = column.push(
                    widget::container(widget::space::horizontal().width(Length::Fixed(78.0)))
                        .padding(0.0)
                        .width(Length::Fill)
                        .height(Length::Fixed(78.0))
                        .align_x(Alignment::Center),
                );
            }

            column = column.push(
                widget::container(widget::text::title4(&self.flags.user_data.full_name))
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
            );

            if let Some((prompt, secret, value_opt)) = &self.common.prompt_opt {
                match value_opt {
                    Some(value) => {
                        let text_input_id = self
                            .common
                            .surface_names
                            .get(&surface_id)
                            .and_then(|id| self.common.text_input_ids.get(id))
                            .cloned()
                            .unwrap_or_else(|| cosmic::widget::Id::new("text_input"));

                        let mut text_input = widget::secure_input(
                            prompt.clone(),
                            value.as_str(),
                            Some(
                                common::Message::Prompt(
                                    prompt.clone(),
                                    !*secret,
                                    Some(value.clone()),
                                )
                                .into(),
                            ),
                            *secret,
                        )
                        .id(text_input_id);

                        // Don't allow input when authenticating
                        if !self.authenticating {
                            text_input = text_input
                                .on_input(|input| {
                                    common::Message::Prompt(prompt.clone(), *secret, Some(input))
                                        .into()
                                })
                                .on_submit(Message::Submit);
                        }

                        if *secret {
                            text_input = text_input.password()
                        }

                        column = column.push(text_input);

                        if self.common.caps_lock && !self.authenticating {
                            column = column.push(widget::text(fl!("caps-lock")));
                        }
                    }
                    None => {
                        column = column.push(widget::text(prompt));
                    }
                }
            }

            // Show authenticating spinner, error message, or subtle fingerprint hint
            // directly underneath the password input without extra blank spacers.
            if self.authenticating {
                column = column.push(
                    widget::container(
                        widget::row::with_capacity(2)
                            .spacing(8.0)
                            .align_y(Alignment::Center)
                            .push(widget::indeterminate_circular().size(16.0))
                            .push(widget::text(fl!("authenticating"))),
                    )
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
                );
            } else if let Some(error) = &self.common.error_opt {
                column = column.push(
                    widget::container(
                        widget::text::caption(error.as_str()).class(theme::Text::Custom(
                            |theme| iced::widget::text::Style {
                                color: Some(theme.cosmic().destructive_text_color().into()),
                                ..Default::default()
                            },
                        )),
                    )
                    .width(Length::Fill)
                    .align_x(Alignment::Center),
                );
            } else if let Some(fp_ev) = &self.fingerprint_event {
                let muted_text = |theme: &cosmic::Theme| {
                    let mut c: iced::Color =
                        theme.cosmic().background(theme.transparent).on.into();
                    c.a = 0.65;
                    iced::widget::text::Style {
                        color: Some(c),
                        ..Default::default()
                    }
                };
                let warning_text = |theme: &cosmic::Theme| iced::widget::text::Style {
                    color: Some(theme.cosmic().warning_text_color().into()),
                    ..Default::default()
                };
                let destructive_text = |theme: &cosmic::Theme| iced::widget::text::Style {
                    color: Some(theme.cosmic().destructive_text_color().into()),
                    ..Default::default()
                };

                let (label, text_style, icon_style): (
                    String,
                    fn(&cosmic::Theme) -> iced::widget::text::Style,
                    Option<theme::Svg>,
                ) = match fp_ev {
                    FingerprintEvent::Ready => (
                        fl!("fingerprint-prompt"),
                        muted_text,
                        Some(theme::Svg::custom(|theme| {
                            let mut c: iced::Color =
                                theme.cosmic().background(theme.transparent).on.into();
                            c.a = 0.65;
                            cosmic::widget::svg::Style { color: Some(c) }
                        })),
                    ),
                    FingerprintEvent::Retry => (
                        fl!("fingerprint-retry"),
                        warning_text,
                        Some(theme::Svg::custom(|theme| cosmic::widget::svg::Style {
                            color: Some(theme.cosmic().warning_text_color().into()),
                        })),
                    ),
                    FingerprintEvent::NoMatch { remaining } => {
                        let remaining: u32 = *remaining;
                        (
                            fl!("fingerprint-no-match", remaining = remaining),
                            warning_text,
                            Some(theme::Svg::custom(|theme| cosmic::widget::svg::Style {
                                color: Some(theme.cosmic().warning_text_color().into()),
                            })),
                        )
                    }
                    FingerprintEvent::LockedOut => {
                        (fl!("fingerprint-locked-out"), destructive_text, None)
                    }
                    FingerprintEvent::Unavailable | FingerprintEvent::Matched => {
                        (String::new(), muted_text, None)
                    }
                };

                if !label.is_empty() {
                    let mut row = widget::row::with_capacity(2)
                        .spacing(6.0)
                        .align_y(Alignment::Center);
                    if let Some(svg_class) = icon_style {
                        row = row.push(
                            widget::icon::from_name("auth-fingerprint-symbolic")
                                .size(14)
                                .icon()
                                .class(svg_class),
                        );
                    }
                    row = row.push(
                        widget::text::caption(label).class(theme::Text::Custom(text_style)),
                    );
                    column = column.push(
                        widget::container(row)
                            .width(Length::Fill)
                            .align_x(Alignment::Center),
                    );
                }
            } else {
                column = column.push(widget::text(""));
            }

            widget::container(column)
                .align_x(Alignment::Center)
                .width(Length::Fill)
        };
        let menu = widget::layer_container(
            iced::widget::row![left_element, right_element].align_y(Alignment::Start),
        )
        .layer(cosmic::cosmic_theme::Layer::Background)
        .padding(16)
        .class(cosmic::theme::Container::Custom(Box::new(
            |theme: &cosmic::Theme| {
                // Use background appearance as the base
                let mut appearance =
                    widget::container::Catalog::style(theme, &cosmic::theme::Container::Background);
                let c: iced::Color = theme.cosmic().background(theme.transparent).base.into();
                appearance.background = Some(iced::Background::Color(c));
                appearance.border = iced::Border::default().rounded(16.0);
                appearance
            },
        )))
        .width(Length::Fill)
        .height(Length::Shrink);
        let menu = if let Some(t) = self.common.rectangle_tracker.as_ref() {
            Element::from(t.container((surface_id, false), menu))
        } else {
            menu.into()
        };
        widget::container(widget::column::with_children(vec![
            widget::space::vertical()
                .height(Length::FillPortion(1))
                .into(),
            menu,
            widget::space::vertical()
                .height(Length::FillPortion(4))
                .into(),
        ]))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::Center)
        .class(cosmic::theme::Container::Transparent)
        .into()
    }
}

/// Implement [`cosmic::Application`] to integrate with COSMIC.
impl cosmic::Application for App {
    /// Default async executor to use with the app.
    type Executor = executor::Default;

    /// Argument received [`cosmic::Application::new`].
    type Flags = Flags;

    /// Message type specific to our [`App`].
    type Message = Message;

    /// The unique application ID to supply to the window manager.
    const APP_ID: &'static str = "com.system76.CosmicGreeter";

    fn core(&self) -> &Core {
        &self.common.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.common.core
    }

    /// Creates the application, and optionally emits command on initialize.
    fn init(mut core: Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        core.set_app_type(cosmic::core::AppType::System);

        let (mut common, common_task) = Common::init(core);
        common.on_output_event = Some(Box::new(|output_event, output| {
            Message::OutputEvent(output_event, output)
        }));
        common.on_session_lock_event = Some(Box::new(Message::SessionLockEvent));
        common.update_user_data(&flags.user_data);

        let already_locked = match flags.lockfile_opt {
            Some(ref lockfile) => lockfile.exists(),
            None => false,
        };

        let mut app = App {
            common,
            flags,
            state: State::Unlocked,
            dropdown_opt: None,
            inhibit_opt: None,
            value_tx_opt: None,
            authenticating: false,
            fingerprint_event: None,
            fp_cancel_tx: None,
        };

        let task = if cfg!(feature = "logind") && app.flags.logind_available {
            if already_locked {
                // Recover previously locked state
                tracing::info!("recovering previous locked state");
                app.state = State::Locking;
                lock()
            } else {
                // When logind is available, wait for lock signal
                Task::none()
            }
        } else {
            // When logind is not available, lock immediately
            tracing::info!("locking immediately");
            app.state = State::Locking;
            lock()
        };

        (app, Task::batch([task, common_task]))
    }

    /// Handle application events here.
    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::None => {}
            Message::Common(common_message) => {
                if matches!(&common_message, common::Message::Prompt(_, _, Some(_)))
                    && self.authenticating
                {
                    self.authenticating = false;
                    self.common.prompt_opt = None;
                }
                return self.common.update(common_message);
            }
            Message::OutputEvent(output_event, output) => {
                match output_event {
                    OutputEvent::Created(output_info_opt) => {
                        tracing::info!("output {}: created", output.id());

                        let surface_id = SurfaceId::unique();
                        let subsurface_id = SurfaceId::unique();

                        if let Some(old_surface_id) =
                            self.common.surface_ids.insert(output.clone(), surface_id)
                        {
                            //TODO: remove old surface?
                            tracing::warn!(
                                "output {}: already had surface ID {:?}",
                                output.id(),
                                old_surface_id
                            );
                            return Task::none();
                        }

                        self.common
                            .subsurface_outputs
                            .insert(subsurface_id, output.clone());

                        let size = if let Some((w, h)) =
                            output_info_opt.as_ref().and_then(|info| info.logical_size)
                        {
                            Some((Some(w as u32), Some(h as u32)))
                        } else {
                            Some((None, None))
                        };
                        match output_info_opt {
                            Some(output_info) => match output_info.name {
                                Some(output_name) => {
                                    self.common
                                        .output_names
                                        .insert(output.clone(), output_name.clone());
                                    self.common
                                        .surface_names
                                        .insert(surface_id, output_name.clone());
                                    self.common
                                        .surface_names
                                        .insert(subsurface_id, output_name.clone());
                                    self.common.surface_images.remove(&surface_id);
                                    self.common.update_wallpapers(&self.flags.user_data);
                                    let text_input_id =
                                        widget::Id::new(format!("input-{output_name}",));
                                    self.common
                                        .text_input_ids
                                        .insert(output_name.clone(), text_input_id.clone());
                                }
                                None => {
                                    tracing::warn!("output {}: no output name", output.id());
                                }
                            },
                            None => {
                                tracing::warn!("output {}: no output info", output.id());
                            }
                        }

                        let unwrapped_size = size
                            .map(|s| (s.0.unwrap_or(1920), s.1.unwrap_or(1080)))
                            .unwrap_or((1920, 1080));
                        let (loc, sub_size) = if unwrapped_size.0 as f32 > MAX_WIDTH {
                            (
                                Point::new(unwrapped_size.0 as f32 / 2. - 400., 32.),
                                Size::new(MAX_WIDTH, unwrapped_size.1 as f32 - 32.),
                            )
                        } else {
                            (
                                Point::new(0., 32.),
                                Size::new(unwrapped_size.0 as f32, unwrapped_size.1 as f32 - 32.),
                            )
                        };
                        self.common.window_size.insert(
                            surface_id,
                            Size::new(unwrapped_size.0 as f32, unwrapped_size.1 as f32),
                        );

                        self.common
                            .subsurface_rects
                            .insert(output.clone(), Rectangle::new(loc, sub_size));

                        let msg = cosmic::surface::action::subsurface(
                            move |_: &mut App| SctkSubsurfaceSettings {
                                parent: surface_id,
                                id: subsurface_id,
                                loc,
                                size: Some(sub_size),
                                z: 10,
                                steal_keyboard_focus: true,
                                gravity: Gravity::BottomRight,
                                offset: (0, 0),
                                input_zone: None,
                            },
                            Some(Box::new(move |app: &App| {
                                app.menu(subsurface_id).map(cosmic::Action::App)
                            })),
                        );

                        if matches!(self.state, State::Locked { .. }) {
                            return cosmic::task::message(cosmic::Action::Surface(
                                cosmic::surface::action::lock(
                                    || LiveSettings {
                                        padding: None,
                                        corners: None,
                                        blur: Some(false),
                                    },
                                    surface_id,
                                    output,
                                    None::<fn() -> cosmic::Element<'static, cosmic::Action<Message>>>,
                                ),
                            ))
                            .chain(cosmic::task::message(cosmic::Action::Surface(msg)));
                        }
                    }
                    OutputEvent::Removed => {
                        tracing::info!("output {}: removed", output.id());
                        match self.common.surface_ids.remove(&output) {
                            Some(surface_id) => {
                                self.common.surface_images.remove(&surface_id);
                                self.common.surface_names.remove(&surface_id);
                                self.common.window_size.remove(&surface_id);
                                if let Some(n) = self.common.surface_names.remove(&surface_id) {
                                    self.common.text_input_ids.remove(&n);
                                }
                                if matches!(self.state, State::Locked { .. }) {
                                    return destroy_lock_surface(surface_id);
                                }
                            }
                            None => {
                                tracing::warn!("output {}: no surface found", output.id());
                            }
                        }
                    }
                    OutputEvent::InfoUpdate(info) => {
                        let size = if let Some((w, h)) = info.logical_size {
                            Some((Some(w as u32), Some(h as u32)))
                        } else {
                            Some((None, None))
                        };
                        let unwrapped_size = size
                            .map(|s| (s.0.unwrap_or(1920), s.1.unwrap_or(1080)))
                            .unwrap_or((1920, 1080));
                        let (loc, sub_size) = if unwrapped_size.0 as f32 > MAX_WIDTH {
                            (
                                Point::new(unwrapped_size.0 as f32 / 2. - 400., 32.),
                                Size::new(MAX_WIDTH, unwrapped_size.1 as f32 - 32.),
                            )
                        } else {
                            (Point::ORIGIN, Size::new(1920., 1080.))
                        };
                        self.common
                            .subsurface_rects
                            .insert(output.clone(), Rectangle::new(loc, sub_size));

                        tracing::info!("output {}: info update", output.id());
                    }
                }
            }
            Message::SessionLockEvent(session_lock_event) => match session_lock_event {
                SessionLockEvent::Focused(..) => {}
                SessionLockEvent::Locked => {
                    tracing::info!("session locked");
                    if matches!(self.state, State::Locked { .. }) {
                        return Task::none();
                    }

                    let username = self.flags.user_data.name.clone();
                    let pam_service = pam_service_name();
                    let (greeter_cfg, _) = cosmic_greeter_config::Config::load();
                    let fp_enabled = greeter_cfg.fingerprint_unlock
                        && greeter_cfg.fingerprint_max_tries > 0;
                    let fp_max_tries = greeter_cfg.fingerprint_max_tries;
                    let (fp_cancel_tx, fp_cancel_rx) = watch::channel(false);
                    if let Some(old_tx) = self.fp_cancel_tx.replace(fp_cancel_tx) {
                        let _ = old_tx.send(true);
                    }
                    self.fingerprint_event = None;

                    let (locked_task, locked_handle) =
                        cosmic::task::stream(cosmic::iced::stream::channel(
                            16,
                            move |mut msg_tx: futures::channel::mpsc::Sender<_>| async move {
                                // Send heartbeat once a second to update time.
                                let heartbeat_future = {
                                    let mut output = msg_tx.clone();
                                    async move {
                                        let mut interval =
                                            tokio::time::interval(Duration::from_secs(1));

                                        loop {
                                            output
                                                .send(cosmic::Action::App(Message::None))
                                                .await
                                                .unwrap();

                                            interval.tick().await;
                                        }
                                    }
                                };

                                let fp_future = {
                                    let username = username.clone();
                                    let mut msg_tx = msg_tx.clone();
                                    async move {
                                        if !fp_enabled {
                                            return;
                                        }
                                        let (fp_tx, mut fp_rx) =
                                            futures::channel::mpsc::channel(16);
                                        let verifier = tokio::spawn(fprintd::run_fingerprint_verify(
                                            username.clone(),
                                            fp_max_tries,
                                            fp_cancel_rx,
                                            fp_tx,
                                        ));

                                        while let Some(ev) = fp_rx.next().await {
                                            let matched = ev == FingerprintEvent::Matched;
                                            let _ = msg_tx
                                                .send(cosmic::Action::App(Message::Fingerprint(ev)))
                                                .await;
                                            if matched {
                                                let acct_user = username.clone();
                                                let acct_tx = msg_tx.clone();
                                                let (_dummy_tx, dummy_rx) = mpsc::channel(1);
                                                let acct_res = task::spawn_blocking(move || {
                                                    pam_acct_mgmt_only(
                                                        pam_service,
                                                        acct_user,
                                                        Conversation {
                                                            msg_tx: acct_tx,
                                                            value_rx: dummy_rx,
                                                        },
                                                    )
                                                })
                                                .await
                                                .unwrap();

                                                match acct_res {
                                                    Ok(()) => {
                                                        tracing::info!(
                                                            "successfully authenticated via fingerprint"
                                                        );
                                                        let _ = msg_tx
                                                            .send(cosmic::Action::App(
                                                                Message::Unlock,
                                                            ))
                                                            .await;
                                                    }
                                                    Err(err) => {
                                                        tracing::warn!(
                                                            "fingerprint acct_mgmt error: {}",
                                                            err
                                                        );
                                                        let _ = msg_tx
                                                            .send(cosmic::Action::App(
                                                                Message::Error(
                                                                    pam_error_to_message(&err),
                                                                ),
                                                            ))
                                                            .await;
                                                    }
                                                }
                                                break;
                                            }
                                        }

                                        let _ = verifier.await;
                                    }
                                };

                                let pam_future = async {
                                    loop {
                                        let attempt_start = tokio::time::Instant::now();
                                        let (value_tx, value_rx) = mpsc::channel(16);
                                        msg_tx
                                            .send(cosmic::Action::App(Message::Channel(value_tx)))
                                            .await
                                            .unwrap();

                                        let pam_res = {
                                            let username = username.clone();
                                            let msg_tx = msg_tx.clone();
                                            task::spawn_blocking(move || {
                                                pam_thread(
                                                    pam_service,
                                                    username,
                                                    Conversation { msg_tx, value_rx },
                                                )
                                            })
                                            .await
                                            .unwrap()
                                        };

                                        match pam_res {
                                            Ok(()) => {
                                                tracing::info!("successfully authenticated");
                                                msg_tx
                                                    .send(cosmic::Action::App(Message::Unlock))
                                                    .await
                                                    .unwrap();
                                                break;
                                            }
                                            Err(err) => {
                                                tracing::warn!("authentication error: {}", err);
                                                msg_tx
                                                    .send(cosmic::Action::App(Message::Error(
                                                        pam_error_to_message(&err),
                                                    )))
                                                    .await
                                                    .unwrap();
                                            }
                                        }

                                        let retry_at = attempt_start + PAM_MIN_ATTEMPT_DURATION;
                                        tokio::time::sleep_until(retry_at).await;
                                    }
                                };

                                let auth_future = async {
                                    futures::join!(pam_future, fp_future);
                                };

                                futures::pin_mut!(heartbeat_future);
                                futures::pin_mut!(auth_future);
                                futures::future::select(heartbeat_future, auth_future).await;
                            },
                        ))
                        .abortable();

                    let mut commands = Vec::with_capacity(self.common.surface_ids.len() + 1);
                    commands.push(locked_task);

                    self.state = State::Locked {
                        task_handle: locked_handle,
                    };

                    // Allow suspend
                    self.inhibit_opt = None;

                    // Create lock surfaces
                    for (output, surface_id) in self.common.surface_ids.iter() {
                        commands.push(cosmic::task::message(cosmic::Action::Surface(
                            cosmic::surface::action::lock(
                                || LiveSettings {
                                    padding: None,
                                    corners: None,
                                    blur: Some(false),
                                },
                                *surface_id,
                                output.clone(),
                                None::<fn() -> cosmic::Element<'static, cosmic::Action<Message>>>,
                            ),
                        )));

                        if let Some((rect, name)) = self
                            .common
                            .subsurface_rects
                            .get(output)
                            .copied()
                            .zip(self.common.output_names.get(output))
                        {
                            let subsurface_id = SurfaceId::unique();
                            self.common
                                .subsurface_outputs
                                .insert(subsurface_id, output.clone());
                            let surface_id = *surface_id;
                            self.common.surface_names.insert(surface_id, name.clone());
                            self.common
                                .surface_names
                                .insert(subsurface_id, name.clone());

                            let msg = cosmic::surface::action::subsurface(
                                move |_: &mut App| SctkSubsurfaceSettings {
                                    parent: surface_id,
                                    id: subsurface_id,
                                    loc: Point::new(rect.x, rect.y),
                                    size: Some(Size::new(rect.width, rect.height)),
                                    z: 10,
                                    steal_keyboard_focus: true,
                                    gravity: Gravity::BottomRight,
                                    offset: (0, 0),
                                    input_zone: None,
                                },
                                Some(Box::new(move |app: &App| {
                                    app.menu(subsurface_id).map(cosmic::Action::App)
                                })),
                            );
                            commands.push(cosmic::task::message(cosmic::Action::Surface(msg)));
                        } else {
                            tracing::error!("no rectangle for subsurface creation...");
                        }
                    }
                    return Task::batch(commands);
                }
                SessionLockEvent::Unlocked => {
                    tracing::info!("session unlocked");
                    if let Some(cancel_tx) = self.fp_cancel_tx.take() {
                        let _ = cancel_tx.send(true);
                    }
                    self.fingerprint_event = None;
                    self.state = State::Unlocked;
                    self.common.prompt_opt = None;

                    let mut commands = Vec::new();
                    for surface_id in self.common.surface_ids.values() {
                        self.common.surface_names.remove(surface_id);
                        self.common.window_size.remove(surface_id);
                        commands.push(destroy_lock_surface(*surface_id));
                    }
                    if cfg!(feature = "logind") && self.flags.logind_available {
                        return Task::batch(commands);
                        // When logind is available, stick around for more lock signals
                    } else {
                        // When logind is not available, exit immediately after unlocking
                        //TODO: cleaner method to exit?
                        process::exit(0);
                    }
                }
                //TODO: handle finished signal
                _ => {}
            },
            Message::Channel(value_tx) => {
                self.value_tx_opt = Some(value_tx);
            }
            Message::BackgroundState(bg_state) => {
                self.flags.user_data.bg_state = bg_state;
                self.flags.user_data.load_wallpapers_as_user();
                self.common.surface_images.clear();
                self.common.update_wallpapers(&self.flags.user_data);
            }
            Message::DropdownToggle(dropdown) => {
                if self.dropdown_opt == Some(dropdown) {
                    self.dropdown_opt = None;
                    return self.common.dropdown_blur_rects(false);
                } else {
                    self.dropdown_opt = Some(dropdown);
                    return self.common.dropdown_blur_rects(true);
                }
            }
            Message::Inhibit(inhibit) => match self.state {
                State::Locked { .. } => {
                    tracing::info!("no need to inhibit sleep when already locked");
                }
                _ => {
                    self.inhibit_opt = Some(inhibit);
                }
            },
            Message::KeyboardLayout(layout_i) => {
                if let Some(keyboard_layout) = &self.common.keyboard_layout {
                    keyboard_layout.set_group(layout_i as u32);
                }
                self.common.current_keyboard_layout = layout_i;
                if self.dropdown_opt == Some(Dropdown::Keyboard) {
                    self.dropdown_opt = None;
                    return self.common.dropdown_blur_rects(false);
                }
            }
            Message::Submit(value) => {
                if value.is_empty() {
                    return Task::none();
                }
                self.common.error_opt = None;
                self.authenticating = true;
                match self.value_tx_opt.take() {
                    Some(value_tx) => {
                        return cosmic::task::future(async move {
                            value_tx.send(value).await.unwrap();
                            Message::Channel(value_tx)
                        });
                    }
                    None => tracing::warn!("tried to submit when value_tx_opt not set"),
                }
            }
            Message::Suspend => {
                #[cfg(feature = "logind")]
                return cosmic::Task::future(async move { crate::logind::suspend().await.err() })
                    .and_then(|err| {
                        tracing::error!("failed to suspend: {:?}", err);
                        cosmic::task::message(cosmic::Action::App(Message::Error(err.to_string())))
                    });
            }
            Message::TimeAppletConfig(config) => {
                self.flags.user_data.time_applet_config = config;
            }
            Message::Error(error) => {
                self.common.error_opt = Some(error);
                self.authenticating = false;
            }
            Message::Fingerprint(event) => {
                self.fingerprint_event = match event {
                    FingerprintEvent::Unavailable | FingerprintEvent::Matched => None,
                    other => Some(other),
                };
            }
            Message::Lock => match self.state {
                State::Unlocked => {
                    tracing::info!("session locking");
                    self.state = State::Locking;
                    // Clear errors
                    self.common.error_opt = None;
                    self.fingerprint_event = None;
                    // Clear value_tx
                    self.value_tx_opt = None;
                    // Reset authenticating state
                    self.authenticating = false;
                    // Try to create lockfile when locking
                    if let Some(ref lockfile) = self.flags.lockfile_opt
                        && let Err(err) = fs::File::create(lockfile)
                    {
                        tracing::warn!("failed to create lockfile {:?}: {}", lockfile, err);
                    }
                    // Tell compositor to lock
                    return lock();
                }
                State::Unlocking => {
                    tracing::info!("session still unlocking");
                }
                State::Locking | State::Locked { .. } => {
                    tracing::info!("session already locking or locked");
                }
            },
            Message::Unlock => {
                match self.state {
                    State::Locked { .. } => {
                        tracing::info!("sessing unlocking");
                        self.state = State::Unlocking;
                        // Stop fingerprint verifier and release reader
                        if let Some(cancel_tx) = self.fp_cancel_tx.take() {
                            let _ = cancel_tx.send(true);
                        }
                        self.fingerprint_event = None;
                        // Clear errors
                        self.common.error_opt = None;
                        // Clear value_tx
                        self.value_tx_opt = None;
                        // Stop authenticating
                        self.authenticating = false;
                        self.common.prompt_opt = None;

                        // Try to delete lockfile when unlocking
                        if let Some(ref lockfile) = self.flags.lockfile_opt
                            && let Err(err) = fs::remove_file(lockfile)
                        {
                            tracing::warn!("failed to remove lockfile {:?}: {}", lockfile, err);
                        }

                        // Destroy lock surfaces
                        let mut commands = Vec::with_capacity(self.common.surface_ids.len() + 1);

                        for surface_id in self.common.surface_ids.values() {
                            self.common.surface_names.remove(surface_id);
                            self.common.window_size.remove(surface_id);
                            commands.push(destroy_lock_surface(*surface_id));
                        }

                        // Tell compositor to unlock
                        commands.push(unlock());

                        // Wait to exit until `Unlocked` event, when server has processed unlock
                        return Task::batch(commands);
                    }
                    State::Locking => {
                        tracing::info!("session still locking");
                    }
                    State::Unlocking | State::Unlocked => {
                        tracing::info!("session already unlocking or unlocked");
                    }
                }
            }
            Message::Surface(a) => {
                return cosmic::task::message(cosmic::Action::Surface(a));
            }
        }
        Task::none()
    }

    // Not used for layer surface window
    fn view(&self) -> Element<'_, Self::Message> {
        unimplemented!()
    }

    /// Creates a view after each update.
    fn view_window(&self, _surface_id: SurfaceId) -> Element<'_, Self::Message> {
        widget::space::horizontal().into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        let mut subscriptions = Vec::with_capacity(7);

        subscriptions.push(self.common.subscription().map(Message::from));

        struct BackgroundSubscription;
        subscriptions.push(
            cosmic_config::config_state_subscription(
                TypeId::of::<BackgroundSubscription>(),
                cosmic_bg_config::NAME.into(),
                cosmic_bg_config::state::State::version(),
            )
            .map(|res| {
                if !res.errors.is_empty() {
                    tracing::info!("errors loading background state: {:?}", res.errors);
                }
                Message::BackgroundState(res.config)
            }),
        );

        struct TimeAppletSubscription;
        subscriptions.push(
            cosmic_config::config_subscription(
                TypeId::of::<TimeAppletSubscription>(),
                "com.system76.CosmicAppletTime".into(),
                TimeAppletConfig::VERSION,
            )
            .map(|res| {
                if !res.errors.is_empty() {
                    tracing::info!("errors loading background state: {:?}", res.errors);
                }
                Message::TimeAppletConfig(res.config)
            }),
        );

        #[cfg(feature = "logind")]
        if self.flags.logind_available {
            subscriptions.push(crate::logind::subscription());
        }

        Subscription::batch(subscriptions)
    }
}
