use crate::redraw::{Policy, Targets};
use crate::reexport::{PopupAnchor, PopupConstraintAdjustment};
use crate::{
    DefaultStyle,
    actions::{ExWlShellCustomActionWithId, IcedNewPopupSettings},
    ime_preedit::ImeState,
    settings::VirtualKeyboardSettings,
    surface_regions::SurfaceRegionsCollector,
    user_interface::{Input, UserInterfaces},
    window::window_manager::WindowManager,
};
use crate::{ExWlSettings, InputRegion};
use crate::{
    actions::ExWlShellCustomAction, clipboard::ExWlShellClipboard, conversion, error::Error,
};
use crate::{event::WindowEvent as ExWlShellWindowEvent, gesture, proxy::IcedProxy};
use exwlshellev::{
    DisplayWrapper, ExWlGlobalShellState, ExWlShellEvent, NewPopUpSettings,
    PopUpRepositionSettings, PopupPlacement, RefreshRequest, WindowWrapper,
    id::Id as ExWlShellId,
    reexport::{
        wayland_client::{ButtonState, WEnum},
        zwp_virtual_keyboard_v1,
    },
};
use exwlshellev::{ExWlShellBroadcast, ExWlShellInitEvent, ForeignHandleState, InitRequest};
#[cfg(all(feature = "linux-theme-detection", target_os = "linux"))]
use futures::StreamExt;
#[cfg(not(all(feature = "linux-theme-detection", target_os = "linux")))]
use iced_core::theme::Mode;
use iced_core::{
    Event as IcedEvent, theme,
    window::{Event as IcedWindowEvent, Id as IcedId, RedrawRequest},
};
use iced_core::{Size, mouse::Cursor};
use iced_futures::{Executor, Runtime};
use iced_graphics::{Compositor, Shell, compositor};
use iced_program::Instance;
use iced_program::Program as IcedProgram;
use iced_runtime::Action;
use iced_runtime::user_interface;
use iced_wayland_subscriber::shell;
use std::sync::OnceLock;
use std::time::Instant;
use std::vec;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    mem,
    os::fd::AsFd,
    sync::Arc,
    time::Duration,
};
use window_manager::Window;
mod state;
mod window_manager;
use crate::reexport::WlConnection;
static WL_CONNECTION: OnceLock<WlConnection> = OnceLock::new();

fn set_wlconnection(connection: WlConnection) {
    WL_CONNECTION.set(connection).expect("it should be safe");
}

/// Get the wl_connection of the iced_exwlshell
/// Only should be used after enter the eventloop
pub fn get_wlconnection() -> WlConnection {
    WL_CONNECTION
        .get()
        .cloned()
        .expect("This api should be used during eventloop of iced_exwlshell")
}

type MultiRuntime<E, Message> = Runtime<E, IcedProxy<Action<Message>>, Action<Message>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentRecovery {
    Reconfigure,
    Recreate,
    Report,
    Fatal,
}

fn present_recovery(error: &compositor::SurfaceError) -> PresentRecovery {
    match error {
        compositor::SurfaceError::Outdated => PresentRecovery::Reconfigure,
        compositor::SurfaceError::Lost => PresentRecovery::Recreate,
        compositor::SurfaceError::Timeout | compositor::SurfaceError::Other => {
            PresentRecovery::Report
        }
        compositor::SurfaceError::OutOfMemory => PresentRecovery::Fatal,
    }
}

// a dispatch loop, another is listen loop
pub fn run<P>(
    program: P,
    namespace: &str,
    wl_settings: ExWlSettings,
    lock: bool,
    on_new_shell: Option<crate::NewShellHook<P::Message>>,
    redraw_policy: Policy<P::Message>,
) -> Result<(), Error>
where
    P: IcedProgram + 'static,
    P::Theme: DefaultStyle,
    P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
{
    let settings = program.settings();

    let compositor_settings: iced_graphics::Settings = iced_graphics::Settings {
        default_font: settings.default_font,
        default_text_size: settings.default_text_size,
        antialiasing: settings
            .antialiasing
            .then_some(iced_graphics::Antialiasing::MSAAx4),
        vsync: settings.vsync,
    };
    struct ContextEv<P>
    where
        P: IcedProgram + 'static,
        P::Theme: DefaultStyle,
        P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
    {
        context_state: ContextState<
            Context<
                P,
                <P as iced_program::Program>::Executor,
                <P::Renderer as iced_graphics::compositor::Default>::Compositor,
            >,
        >,
        waiting_shell_events: VecDeque<(exwlshellev::id::Id, ExWlShellWindowEvent)>,
        waiting_broadcast_events: VecDeque<ExWlShellWindowEvent>,
        virtual_keyboard_support: Option<VirtualKeyboardSettings>,
    }

    let virtual_keyboard_support = wl_settings.virtual_keyboard_support;
    let context_ev = ContextEv {
        context_state: ContextState::None,
        waiting_shell_events: VecDeque::new(),
        waiting_broadcast_events: VecDeque::new(),
        virtual_keyboard_support,
    };
    let mut wl_context = exwlshellev::ExWlEventLoopBuilder::new(namespace)
        .with_start_mode(wl_settings.layer_settings.start_mode)
        .with_events_transparent(wl_settings.layer_settings.events_transparent)
        .with_size(wl_settings.layer_settings.size)
        .with_layer(wl_settings.layer_settings.layer)
        .with_anchor(wl_settings.layer_settings.anchor)
        .with_exclusive_zone(wl_settings.layer_settings.exclusive_zone)
        .with_margin(wl_settings.layer_settings.margin)
        .with_keyboard_interacivity(wl_settings.layer_settings.keyboard_interactivity)
        .with_blur_option(wl_settings.layer_settings.blur_option)
        .with_connection(wl_settings.with_connection)
        .attach(context_ev)
        .expect("Cannot create context for exwlshellev");

    set_wlconnection(wl_context.wl_connection());

    let message_sender = wl_context
        .register(|window, mut shell_context, action: Action<P::Message>| {
            let ContextState::Context(context) = &mut window.context_state else {
                unreachable!("context state is not initialized");
            };
            context.handle_user_action(shell_context.global_state_mut(), action);
        })
        .unwrap();

    let boot_span = iced_debug::boot();
    let proxy = IcedProxy::new(message_sender);

    #[cfg(feature = "debug")]
    {
        let proxy = proxy.clone();

        iced_debug::on_hotpatch(move || {
            proxy.send_action(Action::Reload);
        });
    }

    let proxy_back = proxy.clone();
    let mut runtime: MultiRuntime<P::Executor, P::Message> = {
        let executor = P::Executor::new().map_err(Error::ExecutorCreationFailed)?;

        Runtime::new(executor, proxy)
    };

    let (application, task) = runtime.enter(|| Instance::new(program));

    if let Some(stream) = iced_runtime::task::into_stream(task) {
        runtime.run(stream);
    }

    runtime.track(iced_futures::subscription::into_recipes(
        runtime.enter(|| application.subscription().map(Action::Output)),
    ));

    #[cfg(all(feature = "linux-theme-detection", target_os = "linux"))]
    let system_theme = {
        let to_mode = |color_scheme| match color_scheme {
            mundy::ColorScheme::NoPreference => theme::Mode::None,
            mundy::ColorScheme::Light => theme::Mode::Light,
            mundy::ColorScheme::Dark => theme::Mode::Dark,
        };

        runtime.run(
            mundy::Preferences::stream(mundy::Interest::ColorScheme)
                .map(move |preferences| {
                    Action::System(iced_runtime::system::Action::NotifyTheme(to_mode(
                        preferences.color_scheme,
                    )))
                })
                .boxed(),
        );

        runtime
            .enter(|| {
                mundy::Preferences::once_blocking(
                    mundy::Interest::ColorScheme,
                    core::time::Duration::from_millis(200),
                )
            })
            .map(|preferences| to_mode(preferences.color_scheme))
            .unwrap_or_default()
    };

    #[cfg(not(all(feature = "linux-theme-detection", target_os = "linux")))]
    let system_theme = Mode::default();

    let context = Context::<
        P,
        <P as iced_program::Program>::Executor,
        <P::Renderer as iced_graphics::compositor::Default>::Compositor,
    >::new(
        application,
        compositor_settings,
        runtime,
        on_new_shell,
        wl_settings.shell_broadcast,
        settings.fonts,
        system_theme,
        proxy_back,
        wl_settings.keep_compositor_alive,
        wl_settings.gestures,
        redraw_policy,
    )
    .lock(lock);

    wl_context.window_context().context_state = ContextState::Context(context);
    boot_span.finish();

    impl<P> exwlshellev::ExWlShellHandler<iced_core::window::Id> for ContextEv<P>
    where
        P: IcedProgram + 'static,
        P::Theme: DefaultStyle,
        P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
    {
        type Ret = ();
        fn on_refresh(
            &mut self,
            mut ev_context: exwlshellev::RefreshEventContext<Self, iced_core::window::Id>,
        ) {
            let ContextState::Context(context) = &mut self.context_state else {
                unreachable!("context state is not initialized");
            };
            let shell_id = ev_context.id();

            let update_view_port = ev_context.resized() || ev_context.scale_factor_changed();
            let state = ev_context.global_state_mut();
            context.handle_refresh_event(state, shell_id, update_view_port);
        }

        fn on_init(
            &mut self,
            state: &mut ExWlGlobalShellState<iced_core::window::Id>,
            event: exwlshellev::ExWlShellInitEvent<iced_core::window::Id>,
        ) -> exwlshellev::InitRequest {
            let mut def_returndata = InitRequest::None;
            match event {
                ExWlShellInitEvent::Start => {
                    def_returndata = InitRequest::RequestBind;
                }
                ExWlShellInitEvent::BindProvide(globals, qh) => {
                    if let Some(virtual_keyboard_setting) = self.virtual_keyboard_support.as_ref() {
                        let virtual_keyboard_manager = globals
                            .bind::<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                                qh,
                                1..=1,
                                (),
                            )
                            .expect("no support virtual_keyboard");
                        let VirtualKeyboardSettings {
                            file,
                            keymap_size,
                            keymap_format,
                        } = virtual_keyboard_setting;
                        let seat = state.get_seat();
                        let virtual_keyboard_in =
                            virtual_keyboard_manager.create_virtual_keyboard(seat, qh, ());
                        virtual_keyboard_in.keymap(
                            (*keymap_format).into(),
                            file.as_fd(),
                            *keymap_size,
                        );
                        state.set_virtual_keyboard(virtual_keyboard_in);
                    }
                }
                _ => {}
            }
            def_returndata
        }

        fn on_normal_dispatch(
            &mut self,
            mut ev_context: exwlshellev::NoIdEventContext<Self, iced_core::window::Id>,
        ) {
            let ContextState::Context(context) = &mut self.context_state else {
                unreachable!("context state is not initialized");
            };
            context.handle_normal_dispatch(ev_context.global_state_mut());
        }

        fn on_window_event(
            &mut self,
            mut ev_context: exwlshellev::HaveIdEventContext<Self, iced_core::window::Id>,
            event: exwlshellev::ExWlShellEvent,
        ) {
            let ContextState::Context(context) = &mut self.context_state else {
                unreachable!("context state is not initialized");
            };
            if let Some(serial) = action_serial(&event) {
                context.action_serial = Some(serial);
            }
            let shell_id = ev_context.id();
            let state = ev_context.global_state_mut();
            let window_event = ExWlShellWindowEvent::from_dispatch(event, state);
            self.waiting_shell_events
                .push_back((shell_id, window_event));

            loop {
                let mut need_continue = false;

                if let Some((shell_id, shell_event)) = self.waiting_shell_events.pop_front() {
                    need_continue = true;
                    context.handle_event(state, shell_id, shell_event);
                }
                if !need_continue {
                    break;
                }
            }
        }
        fn on_broadcast(
            &mut self,
            _context: exwlshellev::NoIdEventContext<Self, iced_core::window::Id>,
            event: ExWlShellBroadcast,
        ) {
            let ContextState::Context(context) = &mut self.context_state else {
                unreachable!("context state is not initialized");
            };
            let window_event = ExWlShellWindowEvent::from_dispatch_broadcast(event);
            self.waiting_broadcast_events.push_back(window_event);
            loop {
                let mut need_continue = false;

                if let Some(shell_event) = self.waiting_broadcast_events.pop_front() {
                    need_continue = true;
                    context.handle_broadcast(shell_event);
                }
                if !need_continue {
                    break;
                }
            }
        }
    }

    wl_context.run()?;
    Ok(())
}

enum ContextState<Context> {
    None,
    Context(Context),
}

/// Input serial for xdg_shell move, window menu and popup grab requests.
fn action_serial(message: &ExWlShellEvent) -> Option<u32> {
    match message {
        ExWlShellEvent::MouseButton {
            state: WEnum::Value(ButtonState::Pressed),
            serial,
            ..
        }
        | ExWlShellEvent::TouchDown { serial, .. } => Some(*serial),
        _ => None,
    }
}

struct Context<P, E, C>
where
    P: IcedProgram + 'static,
    C: Compositor<Renderer = P::Renderer> + 'static,
    E: Executor + 'static,
    P::Theme: DefaultStyle,
    P::Message: 'static,
{
    compositor_settings: iced_graphics::Settings,
    runtime: MultiRuntime<E, P::Message>,
    on_new_shell: Option<crate::NewShellHook<P::Message>>,
    shell_broadcast: shell::ShellSender,
    system_theme: iced_core::theme::Mode,
    fonts: Vec<Cow<'static, [u8]>>,
    compositor: Option<C>,
    window_manager: WindowManager<P, C>,
    cached_layer_dimensions: HashMap<IcedId, (Size<u32>, f32)>,
    clipboard: ExWlShellClipboard,
    user_interfaces: UserInterfaces<P>,
    waiting_shell_actions: Vec<(Option<IcedId>, ExWlShellCustomAction)>,
    pending_window_rebuilds: Vec<IcedId>,
    action_serial: Option<u32>,
    pending_window_controls: Vec<(IcedId, PendingWindowControl)>,
    iced_events: Vec<(IcedId, Input)>,
    gesture_owners: HashMap<IcedId, gesture::Owners>,
    messages: Vec<P::Message>,
    proxy: IcedProxy<Action<P::Message>>,
    time: Instant,
    keep_compositor_alive: bool,
    gestures: bool,
    redraw_policy: Policy<P::Message>,
}

impl<P, E, C> Context<P, E, C>
where
    P: IcedProgram + 'static,
    C: Compositor<Renderer = P::Renderer> + 'static,
    E: Executor + 'static,
    P::Theme: DefaultStyle,
    P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        application: Instance<P>,
        compositor_settings: iced_graphics::Settings,
        runtime: MultiRuntime<E, P::Message>,
        on_new_shell: Option<crate::NewShellHook<P::Message>>,
        shell_broadcast: shell::ShellSender,
        fonts: Vec<Cow<'static, [u8]>>,
        system_theme: iced_core::theme::Mode,
        proxy: IcedProxy<Action<P::Message>>,
        keep_compositor_alive: bool,
        gestures: bool,
        redraw_policy: Policy<P::Message>,
    ) -> Self {
        Self {
            on_new_shell,
            shell_broadcast,
            compositor_settings,
            runtime,
            system_theme,
            fonts,
            keep_compositor_alive,
            gestures,
            compositor: Default::default(),
            window_manager: WindowManager::new(),
            cached_layer_dimensions: HashMap::new(),
            clipboard: ExWlShellClipboard::unconnected(),
            user_interfaces: UserInterfaces::new(application),
            waiting_shell_actions: Default::default(),
            pending_window_rebuilds: Default::default(),
            action_serial: None,
            pending_window_controls: Default::default(),
            iced_events: Default::default(),
            gesture_owners: HashMap::new(),
            messages: Default::default(),
            proxy,
            time: Instant::now(),
            redraw_policy,
        }
    }

    pub fn lock(mut self, lock: bool) -> Self {
        if lock {
            self.waiting_shell_actions
                .push((None, ExWlShellCustomAction::Lock));
        }
        self
    }

    /// Create compositor synchronously. This is a one-time init that must finish
    /// before the first frame can render. Copies iced_winit logic.
    fn create_compositor(&mut self, window: WindowWrapper, display: DisplayWrapper) {
        let shell = Shell::new(self.proxy.clone());
        let compositor_future = C::new(self.compositor_settings, display, window.clone(), shell);
        let mut new_compositor =
            futures::executor::block_on(compositor_future).expect("Cannot create compositor");
        for font in self.fonts.clone() {
            new_compositor.load_font(font);
        }
        self.compositor = Some(new_compositor);
        // Opt-out for clients that don't need clipboard access. Skipping
        // connect() avoids spawning the smithay-clipboard worker thread,
        // which otherwise runs an always-on wayland event loop (~0.4% CPU).
        self.clipboard = if crate::clipboard::is_disabled() {
            ExWlShellClipboard::unconnected()
        } else {
            ExWlShellClipboard::connect(&window)
        };
    }

    fn remove_compositor(&mut self) {
        self.compositor = None;
        self.clipboard = ExWlShellClipboard::unconnected();
    }

    fn handle_event(
        &mut self,
        ev: &mut ExWlGlobalShellState<IcedId>,
        shell_id: ExWlShellId,
        shell_event: ExWlShellWindowEvent,
    ) {
        tracing::debug!(
            "Handle layer shell event, layer_shell_id: {:?},  waiting actions: {}, messages: {}",
            shell_id,
            self.waiting_shell_actions.len(),
            self.messages.len(),
        );

        match shell_event {
            ExWlShellWindowEvent::Closed => self.handle_closed_event(ev, shell_id),
            _ => self.handle_window_event(ev, shell_id, shell_event),
        }
    }

    fn handle_refresh_event(
        &mut self,
        ev: &mut ExWlGlobalShellState<IcedId>,
        shell_id: ExWlShellId,
        // if scale_factor_changed or resized, then update the viewport
        update_view_port: bool,
    ) {
        if self.compositor.is_none() {
            // NOTE: when invoke on_refresh, the unit will always exist
            let shell_window = ev.shell_state_uncheck(shell_id);
            tracing::debug!("creating compositor");
            let window = shell_window.gen_wrapper();
            let display = ev.display_wrapper();
            self.create_compositor(window, display);
        }
        let ex_wlshell_window = ev.shell_state_uncheck(shell_id);
        let unit_id = ex_wlshell_window.id();
        let toplevel_state = ex_wlshell_window.toplevel_state();
        let exwlshellev::dpi::PhysicalSize { width, height } = ex_wlshell_window.physical_size();
        let wayland_scale = ex_wlshell_window.scale_u32();
        // events may not be handled after RequestRefreshWithWrapper in the same
        // interaction, we dispatched them immediately.
        let mut events = Vec::new();
        let (iced_id, window) =
            if let Some((iced_id, window)) = self.window_manager.get_mut_alias(unit_id) {
                if update_view_port {
                    let layout_span = iced_debug::layout(iced_id);
                    window.state.update_view_port(width, height, wayland_scale);
                    if let Some(ui) = self.user_interfaces.ui_mut(&iced_id) {
                        ui.relayout(window.state.viewport().logical_size(), &mut window.renderer);
                    }
                    layout_span.finish();
                    events.push(IcedEvent::Window(IcedWindowEvent::Resized(
                        window.state.window_size_f32(),
                    )));
                }
                (iced_id, window)
            } else {
                let wrapper = ex_wlshell_window.gen_wrapper();
                let iced_id = ex_wlshell_window
                    .get_binding()
                    .copied()
                    .unwrap_or_else(IcedId::unique);
                let shell_type = match ex_wlshell_window.wl_shell_type() {
                    exwlshellev::WlShellType::LayerShell => shell::ShellType::LayerShell,
                    exwlshellev::WlShellType::PopUp => shell::ShellType::PopUp,
                    exwlshellev::WlShellType::XdgTopLevel => shell::ShellType::XdgTopLevel,
                    exwlshellev::WlShellType::InputPanel => shell::ShellType::InputPanel,
                    exwlshellev::WlShellType::SessionLock => shell::ShellType::SessionLock,
                };
                let info = shell::ShellInfo {
                    window: iced_id,
                    shell: shell_type,
                };
                self.shell_broadcast.send(shell::ShellEvent::NewShell(info));
                if shell_type == shell::ShellType::XdgTopLevel {
                    self.shell_broadcast
                        .send(shell::ShellEvent::WindowActivationChanged {
                            window: iced_id,
                            activated: toplevel_state.activated,
                        });
                }
                if let Some(output) = ev
                    .shell_state(unit_id)
                    .and_then(|unit| unit.get_wloutput().cloned())
                    && let Some(info) = ev.get_output_info_of(&output)
                {
                    self.shell_broadcast
                        .send(shell::ShellEvent::WindowOutputChanged {
                            window: iced_id,
                            output: Some(shell::ExWlOutputInfo { output, info }),
                        });
                }
                if let Some(message) = self.on_new_shell.as_ref().and_then(|f| f(info)) {
                    ev.request_refresh_all(RefreshRequest::NextFrame);
                    let (caches, application) = self.user_interfaces.extract_all();
                    update(
                        application,
                        &mut self.runtime,
                        &mut vec![message],
                        &mut self.waiting_shell_actions,
                    );
                    for (_, window) in self.window_manager.iter_mut() {
                        window.state.synchronize(application);
                    }
                    iced_debug::theme_changed(|| {
                        self.window_manager
                            .first()
                            .and_then(|window| theme::Base::palette(window.state.theme()))
                    });
                    for (iced_id, cache) in caches {
                        let Some(window) = self.window_manager.get_mut(iced_id) else {
                            continue;
                        };
                        self.user_interfaces.build(
                            iced_id,
                            cache,
                            &mut window.renderer,
                            window.state.viewport().logical_size(),
                        );
                    }
                }

                let is_first = self.window_manager.is_empty();

                let window = self.window_manager.insert(
                    iced_id,
                    (width, height),
                    wayland_scale,
                    wrapper,
                    self.user_interfaces.application(),
                    self.compositor
                        .as_mut()
                        .expect("It should have been created"),
                    self.system_theme,
                );
                window.state.set_toplevel_state(toplevel_state);
                let (ready, still_pending) = mem::take(&mut self.pending_window_controls)
                    .into_iter()
                    .partition(|(id, _)| *id == iced_id);
                self.pending_window_controls = still_pending;
                for (_, control) in ready {
                    apply_window_control(ev, window, control);
                }

                iced_debug::theme_changed(|| {
                    if is_first {
                        theme::Base::palette(window.state.theme())
                    } else {
                        None
                    }
                });

                let theme = window.state.theme().mode();
                if self.system_theme != theme {
                    self.runtime
                        .broadcast(iced_futures::subscription::Event::SystemThemeChanged(theme));
                }

                self.user_interfaces.build(
                    iced_id,
                    user_interface::Cache::default(),
                    &mut window.renderer,
                    window.state.viewport().logical_size(),
                );

                events.push(IcedEvent::Window(IcedWindowEvent::Opened {
                    position: None,
                    size: window.state.window_size_f32(),
                }));
                (iced_id, window)
            };

        let compositor = self
            .compositor
            .as_mut()
            .expect("The compositor should have been created");

        let mut ui = self
            .user_interfaces
            .ui_mut(&iced_id)
            .expect("Get User interface");

        let cursor = if ev.is_mouse_surface(unit_id) {
            window.state.cursor()
        } else {
            Cursor::Unavailable
        };

        events.push(IcedEvent::Window(IcedWindowEvent::RedrawRequested(
            Instant::now(),
        )));

        let draw_span = iced_debug::draw(iced_id);
        let (ui_state, statuses) = ui.update(
            &events,
            cursor,
            &mut window.renderer,
            &mut self.clipboard,
            &mut self.messages,
        );

        let mut regions = SurfaceRegionsCollector::default();
        ui.operate(&window.renderer, &mut regions);
        if let Some(shell_state) = ev.shell_state_mut(unit_id) {
            if !regions.blur.is_empty() {
                shell_state.stage_blur_region_if_changed(regions.blur);
            }
            if !regions.input.is_empty() {
                shell_state.stage_input_region_if_changed(regions.input);
            }
        }

        let physical_size = window.state.viewport().physical_size();

        if self
            .cached_layer_dimensions
            .get(&iced_id)
            .is_none_or(|(size, scale)| {
                *size != physical_size || *scale != window.state.viewport().scale_factor()
            })
        {
            self.cached_layer_dimensions.insert(
                iced_id,
                (physical_size, window.state.viewport().scale_factor()),
            );

            compositor.configure_surface(
                &mut window.surface,
                physical_size.width,
                physical_size.height,
            );
        }

        for (idx, event) in events.into_iter().enumerate() {
            let status = statuses
                .get(idx)
                .cloned()
                .unwrap_or(iced_core::event::Status::Ignored);
            self.runtime
                .broadcast(iced_futures::subscription::Event::Interaction {
                    window: iced_id,
                    event,
                    status,
                });
        }

        ui.draw(
            &mut window.renderer,
            window.state.theme(),
            &iced_core::renderer::Style {
                text_color: window.state.text_color(),
            },
            cursor,
        );
        draw_span.finish();

        // get layer_shell_id so that layer_shell_window can be drop, and ev can be borrow mut
        let shell_id = unit_id;

        Self::handle_ui_state(ev, window, ui_state, false, true);

        window.draw_preedit();

        let present_span = iced_debug::present(iced_id);
        match compositor.present(
            &mut window.renderer,
            &mut window.surface,
            window.state.viewport(),
            window.state.background_color(),
            || {
                ev.request_next_present(shell_id);
            },
        ) {
            Ok(()) => {
                present_span.finish();
            }
            Err(error) => {
                present_span.finish();
                match present_recovery(&error) {
                    PresentRecovery::Fatal => {
                        panic!("{error:?}");
                    }
                    PresentRecovery::Reconfigure => {
                        compositor.configure_surface(
                            &mut window.surface,
                            physical_size.width,
                            physical_size.height,
                        );
                        ev.request_refresh(shell_id, RefreshRequest::NextFrame);
                    }
                    PresentRecovery::Recreate => {
                        let surface_window =
                            Arc::new(ev.shell_state_uncheck(shell_id).gen_wrapper());
                        window.surface = compositor.create_surface(
                            surface_window,
                            physical_size.width,
                            physical_size.height,
                        );
                        ev.request_refresh(shell_id, RefreshRequest::NextFrame);
                    }
                    PresentRecovery::Report => {
                        tracing::error!("Error {error:?} when presenting surface.");
                    }
                }
            }
        }
    }

    fn handle_closed_event(
        &mut self,
        ev: &mut ExWlGlobalShellState<IcedId>,
        shell_id: ExWlShellId,
    ) {
        let Some(iced_id) = self
            .window_manager
            .get_alias(shell_id)
            .map(|(iced_id, _)| iced_id)
            .or_else(|| ev.shell_state(shell_id)?.get_binding().copied())
        else {
            return;
        };
        self.cached_layer_dimensions.remove(&iced_id);
        self.window_manager.remove(iced_id);
        self.user_interfaces.remove(&iced_id);
        self.iced_events.retain(|(id, _)| *id != iced_id);
        self.gesture_owners.remove(&iced_id);
        for (_, action) in self
            .waiting_shell_actions
            .extract_if(.., |(target, _)| *target == Some(iced_id))
        {
            abandon_action(action, ForeignHandleState::Cancelled);
        }
        self.pending_window_controls
            .retain(|(id, _)| *id != iced_id);
        self.shell_broadcast.forget(iced_id);
        self.runtime
            .broadcast(iced_futures::subscription::Event::Interaction {
                window: iced_id,
                event: IcedEvent::Window(IcedWindowEvent::Closed),
                status: iced_core::event::Status::Ignored,
            });
        // if now there is no windows now, then break the compositor, and unlink the clipboard
        // unless opted-in to keep the compositor alive
        if self.window_manager.is_empty() && !self.keep_compositor_alive {
            self.remove_compositor();
        }
    }

    fn handle_broadcast(&mut self, shell_event: ExWlShellWindowEvent) {
        match shell_event {
            ExWlShellWindowEvent::OutputAdded(info) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::OutputAdded(info));
            }
            ExWlShellWindowEvent::OutputUpdated(info) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::OutputUpdated(info));
            }
            ExWlShellWindowEvent::OutputRemoved(info) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::OutputRemoved(info.clone()));
            }
            ExWlShellWindowEvent::Locked => {
                self.shell_broadcast.send(shell::ShellEvent::Locked);
            }
            ExWlShellWindowEvent::LockDenied => {
                self.shell_broadcast.send(shell::ShellEvent::LockDenied);
            }
            ExWlShellWindowEvent::LockFinished => {
                self.shell_broadcast.send(shell::ShellEvent::LockedFinished);
            }

            _ => {}
        }
    }
    fn handle_window_event(
        &mut self,
        ev: &ExWlGlobalShellState<IcedId>,
        shell_id: ExWlShellId,
        event: ExWlShellWindowEvent,
    ) {
        if let ExWlShellWindowEvent::ForeignParentDestroyed
        | ExWlShellWindowEvent::ToplevelExported(_) = &event
        {
            let Some(&window) = ev.shell_state(shell_id).and_then(|unit| unit.get_binding()) else {
                return;
            };
            self.shell_broadcast.send(match event {
                ExWlShellWindowEvent::ToplevelExported(handle) => {
                    shell::ShellEvent::ToplevelExported { window, handle }
                }
                _ => shell::ShellEvent::ForeignParentDestroyed { window },
            });
            return;
        }
        let Some((iced_id, window)) = self.window_manager.get_mut_alias(shell_id) else {
            return;
        };

        match &event {
            ExWlShellWindowEvent::ToplevelStateChanged(state) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::WindowActivationChanged {
                        window: iced_id,
                        activated: state.activated,
                    });
            }
            ExWlShellWindowEvent::OutputChanged(output) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::WindowOutputChanged {
                        window: iced_id,
                        output: output.clone(),
                    });
            }
            ExWlShellWindowEvent::CursorEnter { pointer, .. }
                if window.mouse_interaction.is_none() =>
            {
                ev.set_cursor(
                    exwlshellev::Cursor::Shape(exwlshellev::CursorShape::Default),
                    pointer,
                );
                use iced_core::mouse::Interaction;
                window.mouse_interaction = Some(Interaction::None);
            }
            ExWlShellWindowEvent::CursorLeft(_) => {
                window.mouse_interaction = None;
            }
            ExWlShellWindowEvent::NewActivationToken(token) => {
                self.shell_broadcast
                    .send(shell::ShellEvent::NewActivationToken {
                        window: iced_id,
                        token: token.clone(),
                    });
            }
            _ => {}
        }
        // In previous implementation, event without layer_shell_id won't call `update` here, but
        // will broadcast to the application. I'm not sure why, but I think it is
        // reasonable to call `update` here.
        window
            .state
            .update(&event, self.user_interfaces.application());
        if let ExWlShellWindowEvent::Scroll {
            deltas,
            frame,
            stop,
        } = event
        {
            let exposed_frame = self.gestures.then_some(frame);
            self.iced_events.extend(
                conversion::scroll_events(deltas, window.state.application_scale_factor())
                    .map(|event| (iced_id, Input::Event(event, exposed_frame))),
            );
            if let Some(stop) = stop.filter(|_| self.gestures) {
                let gesture = gesture::Gesture::Stop(stop);
                let position = window.state.cursor().position();
                self.iced_events
                    .push((iced_id, Input::Gesture(gesture, position)));
            }
        } else if let ExWlShellWindowEvent::PointerGesture(gesture) = event {
            if self.gestures {
                let gesture = gesture::Gesture::from_pointer(
                    gesture,
                    window.state.application_scale_factor(),
                );
                // Later events in this batch may move the cursor before we deliver the gesture.
                let position = window.state.cursor().position();
                self.iced_events
                    .push((iced_id, Input::Gesture(gesture, position)));
            }
        } else if let Some(event) = conversion::window_event(
            event,
            window.state.application_scale_factor(),
            window.state.modifiers(),
        ) {
            self.iced_events.push((iced_id, Input::Event(event, None)));
        }
    }

    fn handle_user_action(
        &mut self,
        ev: &mut ExWlGlobalShellState<IcedId>,
        action: Action<P::Message>,
    ) {
        let mut should_exit = false;
        run_action(
            &mut self.user_interfaces,
            &mut self.compositor,
            action,
            &mut self.messages,
            &mut self.clipboard,
            &mut self.waiting_shell_actions,
            &mut should_exit,
            &mut self.window_manager,
            &mut self.system_theme,
            &mut self.runtime,
            ev,
            self.action_serial,
            &mut self.pending_window_controls,
        );
        if should_exit {
            ev.exit();
        }
    }

    fn handle_exwlshell_action(
        &mut self,
        ev: &mut ExWlGlobalShellState<IcedId>,
        mut iced_id: Option<IcedId>,
        action: ExWlShellCustomAction,
        batch: &[(Option<IcedId>, ExWlShellCustomAction)],
    ) {
        let exshell_window;
        macro_rules! ref_mut_exwlshell_window {
            ($ev: ident, $iced_id: ident, $exshell_id: ident, $layer_shell_window: ident) => {
                if $iced_id.is_none() {
                    // Make application also works
                    if let Some(window) = self.window_manager.first() {
                        $iced_id = Some(window.iced_id);
                        $exshell_id = Some(window.id);
                    }
                    if $iced_id.is_none() {
                        tracing::error!(
                            "Here should be an id, it is a bug, please report an issue for us"
                        );
                        return;
                    }
                }
                if let Some(ls_window) =
                    $exshell_id.and_then(|exshell_id| $ev.shell_state_mut(exshell_id))
                {
                    exshell_window = ls_window;
                } else {
                    return;
                }
            };
        }

        // check if window is ready
        let mut exshell_id = iced_id
            .and_then(|iced_id| self.window_manager.get(iced_id))
            .map(|window| window.id);
        if let Some(id) = iced_id
            && exshell_id.is_none()
        {
            if window_in_flight(id, batch, ev)
                || window_in_flight(id, &self.waiting_shell_actions, ev)
            {
                // still waiting
                self.waiting_shell_actions.push((iced_id, action));
            } else {
                tracing::warn!("action for unknown window {id:?}, dropping");
                abandon_action(action, ForeignHandleState::NoSurface);
            }
            return;
        }
        match action {
            ExWlShellCustomAction::BlurOptionChange(blur_option) => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_blur_option(blur_option);
            }
            ExWlShellCustomAction::LayoutChange { anchor, size } => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_layout(anchor, size);
            }
            ExWlShellCustomAction::LayerChange(layer) => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_layer(layer);
            }
            ExWlShellCustomAction::MarginChange(margin) => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_margin(margin);
            }
            ExWlShellCustomAction::ExclusiveZoneChange(zone_size) => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_exclusive_zone(zone_size);
            }
            ExWlShellCustomAction::KeyboardInteractivityChange(keyboard_interactivity) => {
                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                exshell_window.set_keyboard_interactivity(keyboard_interactivity);
            }
            ExWlShellCustomAction::RequestActivationToken(sink) => {
                if let Some(id) = exshell_id {
                    ev.request_activation_token(id, sink);
                }
            }
            ExWlShellCustomAction::AcceptFileDrops => {
                if let Some(id) = exshell_id {
                    ev.accept_file_drops(id);
                }
            }
            ExWlShellCustomAction::StartFileDrag { paths, icon, ended } => match exshell_id {
                Some(id) => ev.start_file_drag(id, paths, icon, ended),
                None => ended.deliver(exwlshellev::DragEnd::Cancelled),
            },
            ExWlShellCustomAction::SetForeignParent(parent) => {
                if let Some(id) = exshell_id {
                    ev.set_foreign_parent(id, parent);
                }
            }
            ExWlShellCustomAction::ExportToplevel(sink) => match exshell_id {
                Some(id) => ev.export_toplevel(id, sink),
                None => sink.deliver(ForeignHandleState::NoSurface),
            },
            ExWlShellCustomAction::UnexportToplevel => {
                if let Some(id) = exshell_id {
                    ev.unexport_toplevel(id);
                }
            }
            ExWlShellCustomAction::SetInputRegion(set_region) => {
                let wl_compositor = ev.wl_compositor();
                let qh = ev.qh();
                let region = wl_compositor.create_region(qh, ());
                let set_region = set_region.0;

                ref_mut_exwlshell_window!(ev, iced_id, exshell_id, layer_shell_window);
                let window_size = exshell_window.physical_size();

                let mut input_region =
                    InputRegion::new(region, window_size.width, window_size.height);
                set_region(&mut input_region);

                exshell_window
                    .get_wlsurface()
                    .set_input_region(input_region.region());

                exshell_window.reset_staged_input_region(input_region.staged_input_region());
                exshell_window.get_wlsurface().commit();
            }
            ExWlShellCustomAction::VirtualKeyboardPressed { key } => {
                use exwlshellev::reexport::wayland_client::KeyState;
                let ky = ev.get_virtual_keyboard().unwrap();
                let current_time = Instant::now();
                let time_stamp = (current_time - self.time).as_millis() as u32;
                ky.key(time_stamp, key, KeyState::Pressed.into());
                // NOTE: add delay time
                let time = time_stamp + 100;
                ev.set_virtual_key_release(exwlshellev::VirtualKeyRelease {
                    delay: Duration::from_micros(100),
                    time,
                    key,
                });
            }
            ExWlShellCustomAction::NewLayerShell {
                settings,
                id: iced_id,
            } => {
                let _ = ev.create_layershell(settings, iced_id);
            }
            ExWlShellCustomAction::Lock => {
                ev.request_lock();
            }
            ExWlShellCustomAction::UnLock => {
                ev.request_unlock();
            }
            ExWlShellCustomAction::NewBaseWindow {
                settings,
                id: iced_id,
            } => {
                ev.create_xdg_base_window(settings.into(), iced_id);
            }
            ExWlShellCustomAction::RemoveWindow => {
                if let Some(shell_id) = exshell_id {
                    ev.request_close(shell_id)
                }
            }
            ExWlShellCustomAction::RedrawWindow => {
                let Some(redraw_id) = iced_id else {
                    return;
                };
                if !self.pending_window_rebuilds.contains(&redraw_id) {
                    self.pending_window_rebuilds.push(redraw_id);
                }
                if let Some(shell_id) = exshell_id {
                    ev.request_refresh(shell_id, RefreshRequest::NextFrame)
                }
            }
            ExWlShellCustomAction::NewPopUp {
                settings,
                id: iced_id,
            } => {
                let IcedNewPopupSettings {
                    size,
                    parent,
                    placement,
                    anchor,
                    gravity,
                    constraint_adjustment,
                    blur_option,
                    grab,
                } = settings;
                let parent_layer_id = match parent {
                    Some(parent) => self.window_manager.get(parent).map(|w| w.id),
                    None => ev.popup_parent_id(),
                };
                let Some(parent_layer_id) = parent_layer_id else {
                    return;
                };
                // Without a grab, the popup leaves the keyboard to its parent.
                let grab_serial = if grab { self.action_serial } else { None };
                let popup_settings = NewPopUpSettings {
                    size,
                    id: parent_layer_id,
                    placement,
                    anchor,
                    gravity,
                    constraint_adjustment,
                    grab_serial,
                    blur_option,
                };

                let _ = ev.create_popup(popup_settings, iced_id);
            }
            ExWlShellCustomAction::PopUpReposition { settings } => {
                let IcedNewPopupSettings {
                    size,
                    placement,
                    anchor,
                    gravity,
                    constraint_adjustment,
                    ..
                } = settings;
                let Some(ex_shell_id) = exshell_id else {
                    return;
                };
                ev.popup_reposition(
                    PopUpRepositionSettings {
                        size,
                        placement,
                        anchor,
                        gravity,
                        constraint_adjustment,
                    },
                    ex_shell_id,
                );
            }
            ExWlShellCustomAction::NewMenu {
                settings: menu_setting,
                id: iced_id,
            } => {
                let Some(parent_layer_shell_id) =
                    ev.pointer_surface_id().or_else(|| ev.popup_parent_id())
                else {
                    return;
                };
                let Some((_, window)) = self.window_manager.get_alias(parent_layer_shell_id) else {
                    return;
                };
                let Some(point) = window.state.mouse_position() else {
                    return;
                };
                let (x, y) = (point.x as i32, point.y as i32);

                let popup_settings = NewPopUpSettings {
                    size: menu_setting.size,
                    id: parent_layer_shell_id,
                    placement: PopupPlacement::Position(exwlshellev::Position { x, y }),
                    anchor: PopupAnchor::TopLeft,
                    gravity: menu_setting.gravity,
                    constraint_adjustment: PopupConstraintAdjustment::FlipX
                        | PopupConstraintAdjustment::FlipY
                        | PopupConstraintAdjustment::SlideX
                        | PopupConstraintAdjustment::SlideY,
                    grab_serial: None,
                    blur_option: menu_setting.blur_option,
                };
                let _ = ev.create_popup(popup_settings, Some(iced_id));
            }
            ExWlShellCustomAction::NewInputPanel {
                settings,
                id: iced_id,
            } => {
                let _ = ev.create_input_panel(settings, iced_id);
            }
            ExWlShellCustomAction::ForgetLastOutput => {
                ev.forget_last_output();
            }
        }
    }

    fn rebuild_pending_windows(&mut self) {
        for rebuild_id in mem::take(&mut self.pending_window_rebuilds) {
            if let Some(window) = self.window_manager.get_mut(rebuild_id)
                && let Some(cache) = self.user_interfaces.remove(&rebuild_id)
            {
                self.user_interfaces.build(
                    rebuild_id,
                    cache,
                    &mut window.renderer,
                    window.state.viewport().logical_size(),
                );
            }
        }
    }

    fn handle_normal_dispatch(&mut self, ev: &mut ExWlGlobalShellState<IcedId>) {
        // NOTE: since normal_dispatch is not a WindowEvent anymore, so we need to address the
        // actions here
        // at each interaction try to resolve those waiting actions.
        let mut batch: VecDeque<_> = mem::take(&mut self.waiting_shell_actions).into();
        while let Some((iced_id, action)) = batch.pop_front() {
            self.handle_exwlshell_action(ev, iced_id, action, batch.make_contiguous());
        }
        self.rebuild_pending_windows();

        if self.iced_events.is_empty() && self.messages.is_empty() {
            return;
        }

        let mut rebuilds = Vec::new();
        for (iced_id, window) in self.window_manager.iter_mut() {
            let interact_span = iced_debug::interact(iced_id);
            let mut inputs = vec![];

            self.iced_events.retain(|(window_id, input)| {
                if *window_id == iced_id {
                    inputs.push(input.clone());
                    false
                } else {
                    true
                }
            });

            if inputs.is_empty() && self.messages.is_empty() {
                continue;
            }

            let owners = self.gesture_owners.entry(iced_id).or_default();

            let (ui_state, statuses, gesture_delivered) = self
                .user_interfaces
                .ui_mut(&iced_id)
                .expect("Get user interface")
                .update_with_gestures(
                    &inputs,
                    owners,
                    window.state.cursor(),
                    &mut window.renderer,
                    &mut self.clipboard,
                    &mut self.messages,
                );
            // The receiver reads the gesture while handling the next event.
            if gesture_delivered {
                ev.request_refresh(window.id, RefreshRequest::NextFrame);
            }
            let window_events = inputs.into_iter().filter_map(|input| match input {
                Input::Event(event, _) => Some(event),
                Input::Gesture(..) => None,
            });

            #[cfg(feature = "unconditional-rendering")]
            let unconditional_rendering = true;
            #[cfg(not(feature = "unconditional-rendering"))]
            let unconditional_rendering = false;
            if Self::handle_ui_state(ev, window, ui_state, unconditional_rendering, false) {
                rebuilds.push((iced_id, window));
            }

            for (event, status) in window_events.zip(statuses) {
                self.runtime
                    .broadcast(iced_futures::subscription::Event::Interaction {
                        window: iced_id,
                        event,
                        status,
                    });
            }
            interact_span.finish();
        }

        if !self.messages.is_empty() {
            // there are n messages, then reset it
            match self.redraw_policy.targets(&self.messages) {
                Targets::All => {
                    ev.request_refresh_all(RefreshRequest::NextFrame);
                }
                Targets::None => {}
                Targets::Window(id) => {
                    if let Some(window) = self.window_manager.get(id) {
                        ev.request_refresh(window.id, RefreshRequest::NextFrame);
                    }
                }
                Targets::Windows(windows) => {
                    windows.into_iter().for_each(|id| {
                        if let Some(window) = self.window_manager.get(id) {
                            ev.request_refresh(window.id, RefreshRequest::NextFrame);
                        }
                    });
                }
            }

            let (caches, application) = self.user_interfaces.extract_all();
            // Update application
            update(
                application,
                &mut self.runtime,
                &mut self.messages,
                &mut self.waiting_shell_actions,
            );

            for (_, window) in self.window_manager.iter_mut() {
                window.state.synchronize(application);
            }
            iced_debug::theme_changed(|| {
                self.window_manager
                    .first()
                    .and_then(|window| theme::Base::palette(window.state.theme()))
            });

            for (iced_id, cache) in caches {
                let Some(window) = self.window_manager.get_mut(iced_id) else {
                    continue;
                };
                self.user_interfaces.build(
                    iced_id,
                    cache,
                    &mut window.renderer,
                    window.state.viewport().logical_size(),
                );
            }
        } else {
            for (iced_id, window) in rebuilds {
                if let Some(cache) = self.user_interfaces.remove(&iced_id) {
                    self.user_interfaces.build(
                        iced_id,
                        cache,
                        &mut window.renderer,
                        window.state.viewport().logical_size(),
                    );
                }
            }
        }
    }

    fn handle_ui_state(
        ev: &mut ExWlGlobalShellState<IcedId>,
        window: &mut Window<P, C>,
        ui_state: user_interface::State,
        unconditional_rendering: bool,
        update_ime: bool,
    ) -> bool {
        match ui_state {
            user_interface::State::Outdated => true,
            user_interface::State::Updated {
                redraw_request,
                input_method,
                mouse_interaction,
                ..
            } => {
                if unconditional_rendering {
                    ev.request_refresh(window.id, RefreshRequest::NextFrame);
                } else {
                    match redraw_request {
                        RedrawRequest::NextFrame => {
                            ev.request_refresh(window.id, RefreshRequest::NextFrame)
                        }
                        RedrawRequest::At(instant) => {
                            ev.request_refresh(window.id, RefreshRequest::At(instant))
                        }
                        RedrawRequest::Wait => {}
                    }
                }

                if update_ime {
                    let ime_flags = window.request_input_method(input_method.clone());
                    match input_method {
                        iced_core::InputMethod::Disabled => {
                            if ime_flags.contains(ImeState::Disabled) {
                                ev.set_ime_allowed(false);
                            }
                        }
                        iced_core::InputMethod::Enabled {
                            purpose,
                            preedit: _,
                            cursor,
                        } => {
                            if ime_flags.contains(ImeState::Allowed) {
                                ev.set_ime_allowed(true);
                            }

                            if ime_flags.contains(ImeState::Update) {
                                ev.set_ime_purpose(conversion::ime_purpose(purpose));
                                ev.set_ime_cursor_area(
                                    exwlshellev::dpi::LogicalPosition::new(cursor.x, cursor.y),
                                    exwlshellev::dpi::LogicalSize {
                                        width: cursor.width,
                                        height: cursor.height,
                                    },
                                    window.id,
                                );
                            }
                        }
                    }
                }

                if Some(mouse_interaction) != window.mouse_interaction
                    && ev.is_mouse_surface(window.id)
                {
                    let state = ev.shell_state_uncheck(window.id);
                    for pointer in state.focused_pointers() {
                        ev.set_cursor(conversion::mouse_interaction(mouse_interaction), pointer);
                    }
                    window.mouse_interaction = Some(mouse_interaction);
                }
                false
            }
        }
    }
}

pub(crate) fn update<P: IcedProgram, E: Executor>(
    application: &mut Instance<P>,
    runtime: &mut MultiRuntime<E, P::Message>,
    messages: &mut Vec<P::Message>,
    waiting_layer_shell_actions: &mut Vec<(Option<iced_core::window::Id>, ExWlShellCustomAction)>,
) where
    P::Theme: DefaultStyle,
    P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
{
    for message in messages.drain(..) {
        // NOTE: avoid something like
        // match message {
        // Message::Unlock => Task::done(message)
        // }
        // Now if it is a unique command, it will be operated immediately
        let message = match message.try_into() {
            Ok(action) => {
                let ExWlShellCustomActionWithId(id, action) = action;
                waiting_layer_shell_actions.push((id, action));
                continue;
            }
            Err(message) => message,
        };
        let task = runtime.enter(|| application.update(message));

        if let Some(stream) = iced_runtime::task::into_stream(task) {
            runtime.run(stream);
        }
    }

    let subscription = runtime.enter(|| application.subscription());
    let recipes = iced_futures::subscription::into_recipes(subscription.map(Action::Output));

    iced_debug::subscriptions_tracked(recipes.len());
    runtime.track(recipes);
}

/// Window controls that can be requested before the window is mapped.
pub(crate) enum PendingWindowControl {
    Maximize(bool),
    ToggleMaximize,
    Minimize,
}

fn apply_window_control<P, C>(
    ev: &ExWlGlobalShellState<IcedId>,
    window: &Window<P, C>,
    control: PendingWindowControl,
) where
    P: IcedProgram + 'static,
    C: Compositor<Renderer = P::Renderer> + 'static,
    P::Theme: DefaultStyle,
{
    match control {
        PendingWindowControl::Maximize(maximized) => ev.request_maximized(window.id, maximized),
        PendingWindowControl::ToggleMaximize => {
            ev.request_maximized(window.id, !window.state.is_maximized())
        }
        PendingWindowControl::Minimize => ev.request_minimized(window.id),
    }
}

/// Check whether window `id` has been requested and is still waiting to register in `window_manager`.
fn window_in_flight(
    id: IcedId,
    waiting_layer_shell_actions: &[(Option<IcedId>, ExWlShellCustomAction)],
    ev: &ExWlGlobalShellState<IcedId>,
) -> bool {
    waiting_layer_shell_actions.iter().any(|(_, action)| {
        matches!(
            action,
            ExWlShellCustomAction::NewBaseWindow { id: new_id, .. }
                | ExWlShellCustomAction::NewLayerShell { id: new_id, .. }
                | ExWlShellCustomAction::NewPopUp { id: new_id, .. }
                | ExWlShellCustomAction::NewMenu { id: new_id, .. }
                | ExWlShellCustomAction::NewInputPanel { id: new_id, .. }
                if *new_id == id
        )
    }) || ev
        .get_unit_iter()
        .any(|unit| unit.get_binding() == Some(&id))
}

/// Complete the sink for an action that will never run, so the awaiting task can finish.
fn abandon_action(action: ExWlShellCustomAction, export: ForeignHandleState) {
    match action {
        ExWlShellCustomAction::ExportToplevel(sink) => sink.deliver(export),
        ExWlShellCustomAction::RequestActivationToken(sink) => {
            sink.deliver(exwlshellev::XdgActivationTokenV1State::NoSurface)
        }
        ExWlShellCustomAction::StartFileDrag { ended, .. } => {
            ended.deliver(exwlshellev::DragEnd::Cancelled)
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_action<P, C, E: Executor>(
    user_interfaces: &mut UserInterfaces<P>,
    compositor: &mut Option<C>,
    event: Action<P::Message>,
    messages: &mut Vec<P::Message>,
    clipboard: &mut ExWlShellClipboard,
    waiting_layer_shell_actions: &mut Vec<(Option<iced_core::window::Id>, ExWlShellCustomAction)>,
    should_exit: &mut bool,
    window_manager: &mut WindowManager<P, C>,
    system_theme: &mut iced_core::theme::Mode,
    runtime: &mut MultiRuntime<E, P::Message>,
    ev: &mut ExWlGlobalShellState<IcedId>,
    action_serial: Option<u32>,
    pending_window_controls: &mut Vec<(IcedId, PendingWindowControl)>,
) where
    P: IcedProgram + 'static,
    C: Compositor<Renderer = P::Renderer> + 'static,
    P::Theme: DefaultStyle,
    P::Message: 'static + TryInto<ExWlShellCustomActionWithId, Error = P::Message>,
{
    use iced_core::widget::operation;
    use iced_runtime::Action;
    use iced_runtime::clipboard;

    use iced_runtime::window::Action as WindowAction;
    match event {
        Action::Output(stream) => match stream.try_into() {
            Ok(action) => {
                let ExWlShellCustomActionWithId(id, action) = action;
                waiting_layer_shell_actions.push((id, action));
            }
            Err(stream) => {
                messages.push(stream);
            }
        },
        Action::Image(action) => match action {
            iced_runtime::image::Action::Allocate(handle, sender) => {
                use iced_core::Renderer as _;

                // TODO: Shared image cache in compositor
                if let Some((_id, window)) = window_manager.iter_mut().next() {
                    window.renderer.allocate_image(&handle, move |allocation| {
                        let _ = sender.send(allocation);
                    });
                }
            }
        },
        Action::Clipboard(action) => match action {
            clipboard::Action::Read { target, channel } => {
                let _ = channel.send(clipboard.read(target));
            }
            clipboard::Action::Write { target, contents } => {
                clipboard.write(target, contents);
            }
        },
        Action::Widget(action) => {
            let mut current_operation = Some(action);

            while let Some(mut operation) = current_operation.take() {
                // kind of suboptimal that we have to iterate over all windows, but since an operation does not have
                // a window id associated with it, this is the best we can do for now
                for (id, window) in window_manager.iter_mut() {
                    if let Some(mut ui) = user_interfaces.ui_mut(&id) {
                        ui.operate(&window.renderer, operation.as_mut());
                    }
                }

                match operation.finish() {
                    operation::Outcome::None => {}
                    operation::Outcome::Some(()) => {}
                    operation::Outcome::Chain(next) => {
                        current_operation = Some(next);
                    }
                }
            }
        }
        Action::Window(action) => match action {
            WindowAction::Close(id) => {
                waiting_layer_shell_actions.push((Some(id), ExWlShellCustomAction::RemoveWindow));
            }
            WindowAction::GetOldest(channel) => {
                let _ = channel.send(window_manager.first_window().map(|(id, _)| *id));
            }
            WindowAction::GetLatest(channel) => {
                let _ = channel.send(window_manager.last_window().map(|(id, _)| *id));
            }
            WindowAction::GetSize(id, channel) => 'out: {
                let Some(window) = window_manager.get(id) else {
                    break 'out;
                };
                let _ = channel.send(window.state.window_size_f32());
            }
            WindowAction::Screenshot(id, channel) => 'out: {
                let Some(window) = window_manager.get_mut(id) else {
                    break 'out;
                };
                let Some(compositor) = compositor else {
                    break 'out;
                };
                let bytes = compositor.screenshot(
                    &mut window.renderer,
                    window.state.viewport(),
                    window.state.background_color(),
                );

                let _ = channel.send(iced_core::window::Screenshot::new(
                    bytes,
                    window.state.viewport().physical_size(),
                    window.state.viewport().scale_factor(),
                ));
            }
            WindowAction::GetScaleFactor(id, channel) => {
                if let Some(window) = window_manager.get_mut(id) {
                    let _ = channel.send(window.state.wayland_scale_factor() as f32);
                };
            }
            WindowAction::Drag(id) => {
                let (Some(window), Some(serial)) = (window_manager.get(id), action_serial) else {
                    tracing::warn!("window::drag: unknown window or no input serial for {id:?}");
                    return;
                };
                ev.request_move(window.id, serial);
            }
            WindowAction::Maximize(id, maximized) => match window_manager.get(id) {
                Some(window) => {
                    apply_window_control(ev, window, PendingWindowControl::Maximize(maximized))
                }
                None if window_in_flight(id, waiting_layer_shell_actions, ev) => {
                    pending_window_controls.push((id, PendingWindowControl::Maximize(maximized)))
                }
                None => tracing::warn!("window::maximize: unknown window {id:?}, dropping"),
            },
            WindowAction::ToggleMaximize(id) => match window_manager.get(id) {
                Some(window) => {
                    apply_window_control(ev, window, PendingWindowControl::ToggleMaximize)
                }
                None if window_in_flight(id, waiting_layer_shell_actions, ev) => {
                    pending_window_controls.push((id, PendingWindowControl::ToggleMaximize))
                }
                None => tracing::warn!("window::toggle_maximize: unknown window {id:?}, dropping"),
            },
            WindowAction::GetMaximized(id, channel) => {
                let _ = channel.send(
                    window_manager
                        .get(id)
                        .is_some_and(|window| window.state.is_maximized()),
                );
            }
            WindowAction::Minimize(id, minimized) => {
                if !minimized {
                    tracing::warn!(
                        "xdg_shell does not support window::minimize(false); ignoring request for {id:?}"
                    );
                } else if let Some(window) = window_manager.get(id) {
                    apply_window_control(ev, window, PendingWindowControl::Minimize);
                } else if window_in_flight(id, waiting_layer_shell_actions, ev) {
                    pending_window_controls.push((id, PendingWindowControl::Minimize));
                } else {
                    tracing::warn!("window::minimize: unknown window {id:?}, dropping");
                }
            }
            WindowAction::GetMinimized(_id, channel) => {
                let _ = channel.send(None);
            }
            WindowAction::GetMode(id, channel) => {
                let mode = if window_manager
                    .get(id)
                    .is_some_and(|window| window.state.is_fullscreen())
                {
                    iced_core::window::Mode::Fullscreen
                } else {
                    iced_core::window::Mode::Windowed
                };
                let _ = channel.send(mode);
            }
            WindowAction::ShowSystemMenu(id) => {
                let (Some(window), Some(serial)) = (window_manager.get(id), action_serial) else {
                    tracing::warn!(
                        "window::show_system_menu: unknown window or no input serial for {id:?}"
                    );
                    return;
                };
                // Convert the pointer position back to surface coordinates for the menu.
                let scale = window.state.application_scale_factor();
                let Some(point) = window.state.mouse_position() else {
                    tracing::warn!("window::show_system_menu: no pointer position for {id:?}");
                    return;
                };
                ev.request_show_window_menu(
                    window.id,
                    serial,
                    (
                        (point.x as f64 * scale) as i32,
                        (point.y as f64 * scale) as i32,
                    ),
                );
            }
            WindowAction::Run(id, f) => {
                if let Some(exshell_id) = window_manager.get(id).map(|window| window.id)
                    && let Some(unit) = ev.shell_state(exshell_id)
                {
                    f(unit);
                }
            }
            _ => {}
        },
        Action::System(action) => match action {
            iced_runtime::system::Action::GetTheme(channel) => {
                let _ = channel.send(*system_theme);
            }
            iced_runtime::system::Action::NotifyTheme(mode) => {
                if mode != *system_theme {
                    *system_theme = mode;

                    runtime.broadcast(iced_futures::subscription::Event::SystemThemeChanged(mode));
                }

                for (_id, window) in window_manager.iter_mut() {
                    window.state.update(
                        &ExWlShellWindowEvent::ThemeChanged(mode),
                        user_interfaces.application(),
                    );
                }

                ev.request_refresh_all(RefreshRequest::NextFrame);
            }

            _ => {}
        },
        Action::Exit => {
            *should_exit = true;
        }
        Action::LoadFont { bytes, channel } => {
            if let Some(compositor) = compositor {
                // TODO: Error handling (?)
                compositor.load_font(bytes.clone());

                let _ = channel.send(Ok(()));
            }
        }
        Action::Reload => {
            for (iced_id, window) in window_manager.iter_mut() {
                if let Some(cache) = user_interfaces.remove(&iced_id) {
                    user_interfaces.build(
                        iced_id,
                        cache,
                        &mut window.renderer,
                        window.state.viewport().logical_size(),
                    );
                }
            }
            ev.request_refresh_all(RefreshRequest::NextFrame);
        }
    }
}
