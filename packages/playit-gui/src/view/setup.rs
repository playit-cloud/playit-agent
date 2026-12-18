use gpui::Focusable;
use gpui_base::{
    A11yDisabledExt,
    input::{Escape, Input, InputAccessibility, InputEditorStyle, InputEvent, Paste},
};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::backend::{CodeError, SetupStep};
use crate::state::LINK_PAGE_URL;

const DOWNLOAD_URL: &str = "https://playit.gg/download";

impl PlayitWindow {
    pub(super) fn create_code_input(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("ABCD-2345")
                .autocorrect(false)
                .validate(|text, _| {
                    // Leave room for separators while editing an eight-character code.
                    text.len() <= 16
                        && text
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b' '))
                });
            input.set_editor_style(InputEditorStyle {
                foreground: theme::text(),
                muted_foreground: theme::placeholder(),
                selection: theme::info().strong.opacity(0.35),
                ..Default::default()
            });
            input.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Setup code".into())),
            );
            input
        });
        cx.subscribe_in(
            &input,
            window,
            |view, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => view.enter_code(window, cx),
                InputEvent::Change => {
                    view.state.edit_code();
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        // The card fits at the minimum window size. If the user has scrolled down
        // into the activity log, bring the controls back on keyboard navigation.
        cx.observe_keystrokes(|view, event, _, cx| {
            if event.keystroke.key == "tab" && matches!(view.state.screen(), Screen::Setup(_)) {
                view.content_scroll.set_offset(Point::default());
                cx.notify();
            }
        })
        .detach();
        input
    }

    pub(super) fn start_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Ignore clicks queued just before the approval was accepted.
        if matches!(self.state.setup, Some(SetupStep::Approved)) {
            return;
        }
        self.setup_task = None;
        self.setup_approved = false;
        self.state.begin_setup();
        self.content_scroll.set_offset(Point::default());
        self.code_input.update(cx, |input, cx| {
            input.set_readonly(false, cx);
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    fn enter_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(code) = self.state.enter_code(&self.code_input.read(cx).value()) else {
            cx.notify();
            return;
        };
        let (updates, mut steps) = mpsc::unbounded_channel();
        let (confirm, finish) = oneshot::channel();
        if self
            .commands
            .send(UiCommand::SubmitLinkCode {
                code,
                updates,
                finish,
            })
            .is_err()
        {
            self.state.setup = Some(SetupStep::Failed(
                "The playit background worker stopped.".into(),
            ));
            cx.notify();
            return;
        }
        self.code_input
            .update(cx, |input, cx| input.set_readonly(true, cx));
        window.blur(cx);
        self.setup_task = Some(cx.spawn_in(window, async move |view, cx| {
            let mut confirm = Some(confirm);
            while let Some(step) = steps.recv().await {
                let updated = view.update_in(cx, |view, window, cx| {
                    if view.state.setup.is_none()
                        || matches!(view.state.setup, Some(SetupStep::EnterCode(_)))
                    {
                        return;
                    }
                    match step {
                        SetupStep::EnterCode(_) => {
                            view.code_input.update(cx, |input, cx| {
                                input.set_readonly(false, cx);
                                input.select_all(window, cx);
                                input.focus(window, cx);
                            });
                        }
                        SetupStep::Approved => {
                            if let Some(confirm) = confirm.take() {
                                let _ = confirm.send(());
                            }
                        }
                        _ if matches!(view.state.setup, Some(SetupStep::CheckingCode)) => {
                            view.code_input
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        _ => {}
                    }
                    view.setup_approved = matches!(step, SetupStep::Approved);
                    view.state.setup = Some(step);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    pub(super) fn render_setup(
        &self,
        step: &SetupStep,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let compact = window.viewport_size().height < px(COMPACT_HEIGHT);
        let card = panel()
            .border_color(theme::border_strong())
            .rounded(px(RADIUS_SM))
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_4()
            .p(px(if compact { 24. } else { 32. }));
        match step {
            SetupStep::EnterCode(_) | SetupStep::CheckingCode => {
                let error = match step {
                    SetupStep::EnterCode(error) => *error,
                    _ => None,
                };
                let checking = matches!(step, SetupStep::CheckingCode);
                let get = if matches!(error, Some(CodeError::Expired | CodeError::AlreadyUsed)) {
                    "Get a new code on playit.gg"
                } else {
                    "Get a code on playit.gg"
                };
                let get_code = text_button("get-code", get)
                    .child(icon(Icon::External, 13., theme::link()))
                    .on_click(|_, _, cx| cx.open_url(LINK_PAGE_URL));
                let instructions = div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(get_code)
                    .child(
                        div()
                            .text_color(theme::muted())
                            .child("Sign in, then enter the code here."),
                    );
                card.child(heading("Step 1 of 2", "Link this computer"))
                    .child(instructions)
                    .child(self.render_code_input(checking, error, window, cx))
                    .child(footer().child("Next, you’ll approve this computer in your browser."))
            }
            SetupStep::WaitingForApproval { url, reconnecting } => {
                let open = url.clone();
                let copy = url.clone();
                let (status, color) = if *reconnecting {
                    (
                        "Connection lost. Retrying automatically…",
                        theme::attention(),
                    )
                } else {
                    ("Waiting for approval…", theme::faint())
                };
                let open_page = large(button(
                    "open-approval",
                    "Open approval page",
                    ButtonStyle::Primary,
                    Some(Icon::External),
                ))
                .on_click(move |_, _, cx| cx.open_url(&open));
                let copy_link = text_button("copy-link", "Copy link").on_click(
                    cx.listener(move |view, _, _, cx| view.copy(copy.clone(), "approval link", cx)),
                );
                let progress = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(color)
                    .child(spinner("approval-check", 14., color))
                    .child(status);
                card.child(heading("Step 2 of 2", "Approve this computer"))
                    .child(description(
                        "Choose Approve on playit.gg. Leave this window open and playit will finish setup automatically.",
                    ))
                    .child(
                        div().flex().items_center().gap_4().child(open_page).child(copy_link),
                    )
                    .child(footer().child(progress).child(restart_button(cx)))
            }
            SetupStep::Approved => {
                let progress = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(spinner("finishing", 14., theme::progress()))
                    .child("Connecting to playit…");
                card.child(heading("Step 2 of 2", "This computer is approved"))
                    .child(progress)
            }
            SetupStep::UpdateRequired => {
                let download = link_button(
                    "download-update",
                    "Download update",
                    DOWNLOAD_URL,
                    ButtonStyle::Primary,
                );
                card.child(heading("Setup", "Update playit to continue"))
                    .child(description("This version of playit isn’t registered. Install the latest version and try again."))
                    .child(div().flex().child(download))
            }
            SetupStep::Failed(message) => {
                let error = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::XCircle, 18., theme::failure()))
                    .child(description(message.clone()));
                card.child(heading("Setup", "Setup didn’t finish"))
                    .child(error)
                    .child(div().flex().child(restart_button(cx)))
            }
        }
    }

    fn render_code_input(
        &self,
        checking: bool,
        error: Option<CodeError>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let focus = self.code_input.focus_handle(cx);
        let focused = focus.is_focused(window);
        let enabled = self
            .state
            .can_submit_code(&self.code_input.read(cx).value());
        let border = if error.is_some() {
            theme::failure()
        } else if focused {
            theme::link()
        } else {
            theme::secondary()
        };
        let paste = focus.clone();
        let label = focus.clone();
        let field = div()
            .id("code-input")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .h(px(44.))
            .px_3()
            .gap_2()
            .rounded(px(RADIUS))
            .border_1()
            .border_color(border)
            .bg(theme::inset())
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                focus.focus(window, cx)
            })
            .when(focused, |field| {
                field.on_mouse_down_out(|_, window, cx| window.blur(cx))
            })
            .on_action(|_: &Escape, window, cx| window.blur(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .font_family(mono_font())
                    .text_size(px(17.))
                    .child(Input::new(&self.code_input)),
            )
            .when(!checking, |field| {
                field.child(
                    text_button("paste-code", "Paste").on_click(move |_, window, cx| {
                        paste.focus(window, cx);
                        paste.dispatch_action(&Paste, window, cx);
                    }),
                )
            });
        let submit = if enabled {
            large(button(
                "submit-code",
                "Continue",
                ButtonStyle::Primary,
                None,
            ))
            .on_click(cx.listener(|view, _, window, cx| view.enter_code(window, cx)))
        } else {
            div()
                .id("submit-code-disabled")
                .role(Role::Button)
                .flex()
                .items_center()
                .rounded(px(RADIUS))
                .bg(theme::interactive())
                .text_color(theme::muted())
                .font_weight(FontWeight::SEMIBOLD)
                .when(checking, |b| {
                    b.gap_2().child(spinner("checking", 14., theme::progress()))
                })
                .child(if checking { "Checking…" } else { "Continue" })
        };
        let hint = match error {
            None => "8 letters or digits. Spaces and hyphens are optional.",
            Some(CodeError::Invalid) => "Enter 8 letters or digits, like ABCD-2345.",
            Some(CodeError::NotFound) => "Code not found. Check the characters or get a new code.",
            Some(CodeError::Expired) => "This code expired. Get a new code to continue.",
            Some(CodeError::AlreadyUsed) => {
                "This code was already used. Get a new code to continue."
            }
            Some(CodeError::Unavailable) => {
                "Couldn’t check the code. Check your connection and try again."
            }
        };
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .id("code-label")
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_click(move |_, window, cx| label.focus(window, cx))
                    .child("Setup code"),
            )
            .child(
                div().flex().items_center().gap_3().child(field).child(
                    submit
                        .flex_none()
                        .w(px(132.))
                        .h(px(44.))
                        .justify_center()
                        .a11y_disabled(!enabled),
                ),
            )
            .child(
                div()
                    .min_h(px(20.))
                    .text_size(px(13.))
                    .text_color(if error.is_some() {
                        theme::failure()
                    } else {
                        theme::faint()
                    })
                    .child(hint),
            )
    }
}

fn description(message: impl Into<SharedString>) -> Div {
    div()
        .w_full()
        .text_color(theme::muted())
        .child(message.into())
}

fn restart_button(cx: &mut Context<PlayitWindow>) -> Stateful<Div> {
    text_button("change-code", "Use another code")
        .on_click(cx.listener(|view, _, window, cx| view.start_setup(window, cx)))
}

fn heading(step: &'static str, title: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::link())
                .child(step),
        )
        .child(
            div()
                .text_size(px(24.))
                .font_weight(FontWeight::BOLD)
                .child(title),
        )
}

fn text_button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .focusable()
        .tab_stop(true)
        .flex()
        .items_center()
        .gap_1()
        .cursor_pointer()
        .font_family(UI_FONT)
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::link())
        .hover(|s| s.text_color(theme::link_hover()).underline())
        .focus_visible(|s| s.text_color(theme::text()).underline())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(label)
}

fn footer() -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .pt_4()
        .border_t_1()
        .border_color(theme::border_strong())
        .text_color(theme::muted())
}
