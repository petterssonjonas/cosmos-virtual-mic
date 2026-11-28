// SPDX-License-Identifier: MPL-2.0
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use cosmic::app::{Settings, Task};
use cosmic::cctk::sctk::reexports::protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1 as token, xdg_activation_v1 as activation,
};
use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, Gravity,
};
use cosmic::cctk::wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop, protocol::wl_registry,
};
use cosmic::iced::runtime::platform_specific::wayland::popup::{SctkPopupSettings, SctkPositioner};
use cosmic::iced::{self, Color, Length, Rectangle, Size, window};
use cosmic::surface::{action, surface_task};
use cosmic::widget::{button, column, container, icon, text};
use cosmic::{Application, Core, Element};
use cosmos_control::diagnostics::{self, Level};
use zbus::Variant;

use crate::app::Mixer;

pub(crate) const MINIMIZE: &str = "minimize";
const MIXER_PATH: &str = "/io/github/petterssonjonas/CosmosVirtualMic";

pub(crate) fn run(executable: PathBuf) -> iced::Result {
    if let Some(fd) = std::env::var("X_PRIVILEGED_WAYLAND_SOCKET")
        .ok()
        .and_then(|fd| fd.parse::<libc::c_int>().ok())
        .filter(|fd| *fd >= 3)
    {
        // Do not pass the panel's auxiliary descriptor to the mixer. fcntl
        // validates the integer descriptor; no ownership is taken here.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let size = match std::env::var("COSMIC_PANEL_SIZE").as_deref() {
        Ok("XS") => 24,
        Ok("M") => 36,
        Ok("L") => 40,
        Ok("XL") => 56,
        _ => 30,
    };
    let settings = Settings::default()
        .size(Size::new(f32::from(size), f32::from(size)))
        .client_decorations(true)
        .transparent(true);
    cosmic::app::run::<Indicator>(settings, (executable, size))
}

#[derive(Clone, Debug)]
enum Message {
    Toggle(Rectangle),
    Closed(window::Id),
    Open,
    OpenWithToken(Option<String>),
    Minimize,
    Minimized(Result<(), String>),
    MixerExited(Option<String>),
}

struct Indicator {
    core: Core,
    executable: PathBuf,
    size: u16,
    popup: Option<window::Id>,
    opening: bool,
    minimizing: bool,
    error: Option<String>,
}

impl Indicator {
    fn close_popup(&mut self) -> Task<Message> {
        self.popup
            .take()
            .map(|id| surface_task(action::destroy_popup(id)))
            .unwrap_or_else(Task::none)
    }

    fn open_mixer(&mut self, token: Option<String>) -> Task<Message> {
        let mut command = tokio::process::Command::new(&self.executable);
        // Connect the mixer to COSMIC itself, not the panel's embedded compositor.
        command
            .env_remove("WAYLAND_SOCKET")
            .env_remove("X_PRIVILEGED_WAYLAND_SOCKET")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
        if let Some(token) = token {
            command.env("XDG_ACTIVATION_TOKEN", token);
        }
        match command.spawn() {
            Ok(mut child) => Task::batch([
                self.close_popup(),
                Task::perform(
                    async move {
                        match child.wait().await {
                            Ok(status) if status.success() => None,
                            Ok(status) => Some(format!("Mixer exited with {status}.")),
                            Err(error) => Some(format!("Cannot wait for the mixer: {error}")),
                        }
                    },
                    |error| cosmic::Action::App(Message::MixerExited(error)),
                ),
            ]),
            Err(error) => {
                self.report(format!("Cannot open the mixer: {error}"));
                Task::none()
            }
        }
    }

    fn report(&mut self, error: String) {
        diagnostics::write(Level::Error, format_args!("{error}"));
        self.error = Some(error);
    }
}

#[derive(Default)]
struct ActivationRequest {
    manager: Option<activation::XdgActivationV1>,
    token: Option<String>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ActivationRequest {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "xdg_activation_v1"
        {
            state.manager = Some(registry.bind(name, 1, queue, ()));
        }
    }
}

delegate_noop!(ActivationRequest: ignore activation::XdgActivationV1);

impl Dispatch<token::XdgActivationTokenV1, ()> for ActivationRequest {
    fn event(
        state: &mut Self,
        _: &token::XdgActivationTokenV1,
        event: token::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let token::Event::Done { token } = event {
            state.token = Some(token);
        }
    }
}

fn activation_token() -> Option<String> {
    // The applet's input serial belongs to the panel's private Wayland server.
    // Ask the host COSMIC compositor for its own xdg-activation token.
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    let socket = if display.is_absolute() {
        display
    } else {
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display)
    };
    let connection = Connection::from_socket(UnixStream::connect(socket).ok()?).ok()?;
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    let mut state = ActivationRequest::default();
    let _registry = connection.display().get_registry(&handle, ());
    queue.roundtrip(&mut state).ok()?;
    let request = state.manager.as_ref()?.get_activation_token(&handle, ());
    request.set_app_id(Mixer::APP_ID.into());
    request.commit();
    queue.roundtrip(&mut state).ok()?;
    state.token.filter(|token| !token.is_empty())
}

async fn minimize() -> Result<(), String> {
    async fn request() -> zbus::Result<()> {
        let connection = zbus::Connection::session().await?;
        let mixer = zbus::Proxy::new(
            &connection,
            Mixer::APP_ID,
            MIXER_PATH,
            "org.freedesktop.DbusActivation",
        )
        .await?;
        let args = Vec::<&str>::new();
        let platform_data: HashMap<&str, Variant<'_>> = HashMap::new();
        mixer
            .call("ActivateAction", &(MINIMIZE, args, platform_data))
            .await
    }

    match tokio::time::timeout(Duration::from_secs(2), request()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(zbus::Error::FDO(error)))
            if matches!(
                *error,
                zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
            ) =>
        {
            Err("The mixer is not open.".into())
        }
        Ok(Err(error)) => Err(format!("Cannot minimize the mixer: {error}")),
        Err(_) => Err("The mixer did not respond.".into()),
    }
}

impl Application for Indicator {
    type Executor = cosmic::executor::Default;
    type Flags = (PathBuf, u16);
    type Message = Message;
    const APP_ID: &'static str = "io.github.petterssonjonas.CosmosVirtualMicApplet";

    fn init(mut core: Core, (executable, size): Self::Flags) -> (Self, Task<Message>) {
        core.window.use_template = false;
        core.window.show_headerbar = false;
        core.window.content_container = false;
        core.set_auto_blur(Default::default());
        let fixed = core
            .main_window_id()
            .map(|id| iced::window::set_resizable(id, false))
            .unwrap_or_else(Task::none);
        (
            Self {
                core,
                executable,
                size,
                popup: None,
                opening: false,
                minimizing: false,
                error: None,
            },
            fixed,
        )
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn style(&self) -> Option<iced::theme::Style> {
        let on = cosmic::theme::active().cosmic().on_bg_color().into();
        Some(iced::theme::Style {
            background_color: Color::TRANSPARENT,
            icon_color: on,
            text_color: on,
        })
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        (self.popup == Some(id)).then_some(Message::Closed(id))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Toggle(rect) => {
                if self.popup.is_some() {
                    return self.close_popup();
                }
                let Some(parent) = self.core.main_window_id() else {
                    return Task::none();
                };
                let id = window::Id::unique();
                self.popup = Some(id);
                let (anchor, gravity) = match std::env::var("COSMIC_PANEL_ANCHOR").as_deref() {
                    Ok("Bottom") => (Anchor::Top, Gravity::Top),
                    Ok("Left") => (Anchor::Right, Gravity::Right),
                    Ok("Right") => (Anchor::Left, Gravity::Left),
                    _ => (Anchor::Bottom, Gravity::Bottom),
                };
                return surface_task(action::app_popup(
                    |_| Default::default(),
                    move |_: &mut Self| SctkPopupSettings {
                        parent,
                        id,
                        positioner: SctkPositioner {
                            anchor,
                            gravity,
                            anchor_rect: Rectangle {
                                x: rect.x.round() as i32,
                                y: rect.y.round() as i32,
                                width: rect.width.round().max(1.0) as i32,
                                height: rect.height.round().max(1.0) as i32,
                            },
                            size_limits: iced::Limits::NONE.min_width(220.0).max_width(220.0),
                            ..Default::default()
                        },
                        parent_size: None,
                        grab: true,
                        close_with_children: false,
                        input_zone: None,
                    },
                    None,
                ));
            }
            Message::Closed(id) if self.popup == Some(id) => self.popup = None,
            Message::Open if !self.opening => {
                self.error = None;
                self.opening = true;
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(activation_token)
                            .await
                            .unwrap_or(None)
                    },
                    |token| cosmic::Action::App(Message::OpenWithToken(token)),
                );
            }
            Message::OpenWithToken(token) => {
                self.opening = false;
                return self.open_mixer(token);
            }
            Message::Minimize if !self.minimizing => {
                self.error = None;
                self.minimizing = true;
                return Task::perform(minimize(), |result| {
                    cosmic::Action::App(Message::Minimized(result))
                });
            }
            Message::Minimized(result) => {
                self.minimizing = false;
                match result {
                    Ok(()) => return self.close_popup(),
                    Err(error) => self.report(error),
                }
            }
            Message::MixerExited(Some(error)) => self.report(error),
            Message::Closed(_) | Message::Open | Message::Minimize | Message::MixerExited(None) => {
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let size = self.size.saturating_sub(8);
        let symbol = icon(
            icon::from_name("microphone-sensitivity-high-symbolic")
                .symbolic(true)
                .size(size)
                .into(),
        )
        .width(Length::Fixed(f32::from(size)))
        .height(Length::Fixed(f32::from(size)));
        button::custom(container(symbol).center(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(0)
            .class(cosmic::theme::Button::AppletIcon)
            .name("Cosmos Virtual Mic")
            .on_press_with_rectangle(|_, bounds| Message::Toggle(bounds))
            .into()
    }

    fn view_window(&self, _id: window::Id) -> Element<'_, Message> {
        let open = button::text("Open mixer")
            .width(Length::Fill)
            .on_press_maybe((!self.opening).then_some(Message::Open));
        let minimize = button::text("Minimize mixer")
            .width(Length::Fill)
            .on_press_maybe((!self.minimizing).then_some(Message::Minimize));
        let mut menu = column::with_children([open.into(), minimize.into()]).spacing(4);
        if let Some(error) = &self.error {
            menu = menu.push(text::caption(error));
        }
        cosmic::widget::autosize::autosize(
            container(menu)
                .width(Length::Fill)
                .padding(8)
                .class(cosmic::theme::Container::Card),
            cosmic::widget::Id::new("cosmos-virtual-mic-indicator-menu"),
        )
        .min_width(220.0)
        .max_width(220.0)
        .into()
    }
}
