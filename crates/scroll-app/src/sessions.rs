use rune::tok::{self, radius, space, type_};
use rune::{Color, El, ScrollSpec, Tx, col, el, oklch, row, text, text_input};
use scroll_core::{ApprovalDecision, Session, SessionStatus, Space, SpaceId, TranscriptEntry};

use crate::connections::ScrollAppState;

fn running_color() -> Color {
    oklch(0.74, 0.16, 148.0)
}

fn attention_color() -> Color {
    oklch(0.78, 0.16, 72.0)
}

fn error_color() -> Color {
    oklch(0.68, 0.19, 25.0)
}

fn status_color(status: &SessionStatus, t: tok::Theme) -> Color {
    match status {
        SessionStatus::Running => running_color(),
        SessionStatus::WaitingForApproval | SessionStatus::WaitingForInput => attention_color(),
        SessionStatus::Error { .. } => error_color(),
        SessionStatus::Idle | SessionStatus::Completed => t.text_secondary,
    }
}

fn other_spaces(s: &ScrollAppState, current: &SpaceId) -> Vec<(SpaceId, String)> {
    s.core
        .spaces()
        .iter()
        .filter(|sp| &sp.id != current)
        .map(|sp| (sp.id.clone(), sp.name.clone()))
        .collect()
}

/// Live Sessions Widget mounted on each Space's Board, showing status counts,
/// highlighting attention-needed Sessions, and allowing selection or Move-to-Space.
pub fn sessions_widget(s: &ScrollAppState, space: &Space, accent: Color, t: tok::Theme) -> El {
    let space_id = space.id.as_str();
    let sessions = s.core.sessions_for_space(&space.id);
    let counts = s.core.session_counts_for_space(&space.id);
    let selected_id = s
        .core
        .selected_session_for_space(&space.id)
        .map(|sess| &sess.summary.id);
    let targets = other_spaces(s, &space.id);

    let mut header = row()
        .key(format!("sessions-widget-header-{space_id}"))
        .w_full()
        .center_y()
        .gap(space::S2)
        .child(
            el().key("widget-dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(if counts.attention > 0 {
                    attention_color()
                } else {
                    accent
                })
                .a11y_hidden(),
        )
        .child(
            text("Sessions")
                .key("sessions-widget-title")
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text(format!("{} running · {} idle", counts.running, counts.idle))
                .key(format!("sessions-counts-{space_id}"))
                .font(type_::MONO_CAPTION.mono())
                .color(t.text_secondary)
                .grow(1.0),
        );

    if counts.attention > 0 {
        header = header.child(
            el().key(format!("sessions-attention-badge-{space_id}"))
                .px(space::S2)
                .py(2.0)
                .radius(radius::SM)
                .fill(attention_color().alpha(0.20))
                .border(1.0, attention_color().alpha(0.65))
                .child(
                    text(format!("{} needs attention", counts.attention))
                        .key("attention-badge-text")
                        .font(type_::MONO_CAPTION.mono())
                        .color(attention_color()),
                ),
        );
    }

    let mut list = col()
        .key(format!("sessions-list-{space_id}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(space::S1)
        .scroll(ScrollSpec::default());

    if sessions.is_empty() {
        list = list.child(
            el().key(format!("sessions-empty-{space_id}"))
                .w_full()
                .py(space::S3)
                .child(
                    text("No active Sessions in this Space · configure Harnesses in Connections.")
                        .key("sessions-empty-text")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    } else {
        for session in sessions {
            let is_selected = selected_id == Some(&session.summary.id);
            list = list.child(session_row(session, is_selected, &targets, accent, t));
        }
    }

    col()
        .key(format!("sessions-widget-{space_id}"))
        .grow(2.0)
        .h(210.0)
        .min_h(0.0)
        .padding(16.0)
        .gap(space::S2)
        .radius(radius::MD)
        .fill(t.card)
        .border(
            1.0,
            if counts.attention > 0 {
                attention_color().alpha(0.55)
            } else {
                t.card_border
            },
        )
        .child(header)
        .child(list)
}

fn session_row(
    session: &Session,
    is_selected: bool,
    targets: &[(SpaceId, String)],
    accent: Color,
    t: tok::Theme,
) -> El {
    let sid = session.summary.id.clone();
    let sid_str = sid.as_str();
    let needs_attention = session.summary.status.needs_attention();
    let st_color = status_color(&session.summary.status, t);

    let row_fill = if is_selected {
        accent.alpha(0.16)
    } else if needs_attention {
        st_color.alpha(0.12)
    } else {
        t.control_track
    };

    let row_border = if is_selected {
        accent.alpha(0.75)
    } else if needs_attention {
        st_color.alpha(0.65)
    } else {
        t.card_border
    };

    let select_sid = sid.clone();
    let mut select_btn = row()
        .key(format!("session-select-{sid_str}"))
        .role("button")
        .label(format!(
            "Open Session {} ({})",
            session.summary.title,
            session.summary.status.label()
        ))
        .focusable(true)
        .grow(1.0)
        .center_y()
        .gap(space::S2)
        .px(space::S2)
        .py(space::S1)
        .radius(radius::SM)
        .hover(t.hover)
        .on_press(move |state: &mut ScrollAppState| {
            state.close_new_session();
            state.core.select_session(&select_sid);
        })
        .child(
            el().key("status-dot")
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(st_color)
                .a11y_hidden(),
        )
        .child(
            text(session.summary.title.as_str())
                .key("title")
                .font(type_::LABEL)
                .color(t.text)
                .grow(1.0),
        )
        .child(
            text(session.summary.harness.display_name())
                .key("harness")
                .font(type_::MONO_CAPTION.mono())
                .color(t.text_secondary),
        );

    if needs_attention {
        select_btn = select_btn.child(
            el().key(format!("session-attention-{sid_str}"))
                .px(space::S2)
                .py(2.0)
                .radius(radius::SM)
                .fill(st_color.alpha(0.22))
                .border(1.0, st_color.alpha(0.70))
                .child(
                    text(session.summary.status.label())
                        .key("status-label")
                        .font(type_::MONO_CAPTION.mono())
                        .color(st_color),
                ),
        );
    } else {
        select_btn = select_btn.child(
            text(session.summary.status.label())
                .key("status-label")
                .font(type_::MONO_CAPTION.mono())
                .color(st_color),
        );
    }

    let mut container = row()
        .key(format!("session-row-{sid_str}"))
        .w_full()
        .center_y()
        .gap(space::S1)
        .px(space::S1)
        .py(2.0)
        .radius(radius::SM)
        .fill(row_fill)
        .border(1.0, row_border)
        .child(select_btn);

    for (target_id, target_name) in targets {
        let move_sid = sid.clone();
        let move_target = target_id.clone();
        container = container.child(
            el().key(format!("session-move-{sid_str}-to-{}", target_id.as_str()))
                .role("button")
                .label(format!("Move {} to {}", session.summary.title, target_name))
                .focusable(true)
                .px(space::S2)
                .py(space::S1)
                .radius(radius::SM)
                .fill(t.card)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(move |state: &mut ScrollAppState| {
                    state.move_session_to_space(&move_sid, move_target.clone());
                })
                .child(
                    text(format!("→ {target_name}"))
                        .key("move-label")
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.text_secondary),
                ),
        );
    }

    container
}

/// Interactive Session Pane displaying live structured transcript, tool calls,
/// inline approval requests, status, Cancel/Stop, and prompt composer.
pub fn session_pane(s: &ScrollAppState, session: &Session, accent: Color, t: tok::Theme) -> El {
    let sid_str = session.summary.id.as_str();
    let targets = other_spaces(s, &session.space_id);

    col()
        .key(format!("session-pane-{sid_str}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, accent.alpha(0.35))
        .child(session_pane_header(session, &targets, t))
        .child(session_pane_transcript(
            session,
            s.supports_interactive_approvals(session.summary.harness),
            t,
        ))
        .child(session_pane_footer(s, session, accent, t))
}

fn session_pane_header(session: &Session, targets: &[(SpaceId, String)], t: tok::Theme) -> El {
    let st_color = status_color(&session.summary.status, t);
    let sid = session.summary.id.clone();
    let space_id = session.space_id.clone();

    let subtitle = match &session.summary.cwd {
        Some(cwd) => format!("{} · {cwd}", session.summary.harness.display_name()),
        None => session.summary.harness.display_name().to_string(),
    };

    let mut header = row()
        .key("session-pane-header")
        .w_full()
        .px(16.0)
        .py(space::S3)
        .center_y()
        .gap(space::S2)
        .border(1.0, t.card_border)
        .child(
            col()
                .key("session-pane-heading")
                .grow(1.0)
                .gap(2.0)
                .child(
                    text(session.summary.title.as_str())
                        .key("session-pane-title")
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text(subtitle)
                        .key("session-pane-subtitle")
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.text_secondary),
                ),
        )
        .child(
            el().key("session-pane-status")
                .px(space::S2)
                .py(space::S1)
                .radius(radius::SM)
                .fill(st_color.alpha(0.18))
                .border(1.0, st_color.alpha(0.60))
                .child(
                    text(session.summary.status.label())
                        .key("session-pane-status-text")
                        .font(type_::MONO_CAPTION.mono())
                        .color(st_color),
                ),
        );

    if matches!(session.summary.status, SessionStatus::Running) {
        let cancel_sid = sid.clone();
        header = header.child(
            el().key("session-pane-cancel")
                .role("button")
                .label("Stop active turn")
                .focusable(true)
                .px(space::S2)
                .py(space::S1)
                .radius(radius::SM)
                .fill(error_color().alpha(0.20))
                .border(1.0, error_color().alpha(0.75))
                .hover(error_color().alpha(0.30))
                .on_press(move |state: &mut ScrollAppState| {
                    state.cancel_session_turn(&cancel_sid);
                })
                .child(
                    text("Stop")
                        .key("cancel-label")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );
    }

    for (target_id, target_name) in targets {
        let move_sid = sid.clone();
        let move_target = target_id.clone();
        header = header.child(
            el().key(format!("session-pane-move-to-{}", target_id.as_str()))
                .role("button")
                .label(format!("Move Session to {target_name}"))
                .focusable(true)
                .px(space::S2)
                .py(space::S1)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(move |state: &mut ScrollAppState| {
                    state.move_session_to_space(&move_sid, move_target.clone());
                })
                .child(
                    text(format!("Move to {target_name}"))
                        .key("move-label")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );
    }

    header.child(
        el().key("session-pane-close")
            .role("button")
            .label("Close Session Pane")
            .focusable(true)
            .px(space::S2)
            .py(space::S1)
            .radius(radius::SM)
            .fill(t.control_track)
            .border(1.0, t.card_border)
            .hover(t.hover)
            .on_press(move |state: &mut ScrollAppState| {
                state.core.clear_selected_session(&space_id);
            })
            .child(
                text("Close")
                    .key("close-label")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
    )
}

fn session_pane_transcript(
    session: &Session,
    supports_interactive_approvals: bool,
    t: tok::Theme,
) -> El {
    let mut list = col()
        .key("session-pane-transcript")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(16.0)
        .gap(space::S2)
        .scroll(ScrollSpec::stick_bottom());

    if session.transcript.is_empty() {
        list = list.child(
            el().key("session-transcript-empty")
                .w_full()
                .py(space::S6)
                .center()
                .child(
                    text("Listening for live Session events…")
                        .key("session-transcript-empty-text")
                        .font(type_::BODY)
                        .color(t.text_secondary),
                ),
        );
    } else {
        for (idx, entry) in session.transcript.iter().enumerate() {
            list = list.child(transcript_entry_card(
                idx,
                entry,
                supports_interactive_approvals,
                t,
            ));
        }
    }

    list
}

fn transcript_entry_card(
    idx: usize,
    entry: &TranscriptEntry,
    supports_interactive_approvals: bool,
    t: tok::Theme,
) -> El {
    let key = format!("session-entry-{idx}");
    match entry {
        TranscriptEntry::UserMessage { text: body } => col()
            .key(key)
            .w_full()
            .padding(space::S3)
            .gap(4.0)
            .radius(radius::SM)
            .fill(t.control_track)
            .border(1.0, t.card_border)
            .child(
                text("User")
                    .key("role")
                    .font(type_::MONO_CAPTION.mono())
                    .color(t.text_secondary),
            )
            .child(
                text(body.as_str())
                    .key("body")
                    .font(type_::BODY)
                    .color(t.text),
            ),
        TranscriptEntry::AssistantMessage {
            text: body,
            streaming,
        } => {
            let role_label = if *streaming {
                "Assistant · streaming…"
            } else {
                "Assistant"
            };
            col()
                .key(key)
                .w_full()
                .padding(space::S3)
                .gap(4.0)
                .radius(radius::SM)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text(role_label)
                        .key("role")
                        .font(type_::MONO_CAPTION.mono())
                        .color(running_color()),
                )
                .child(
                    text(body.as_str())
                        .key("body")
                        .font(type_::BODY)
                        .color(t.text),
                )
        }
        TranscriptEntry::ToolCall {
            tool_name,
            summary,
            output,
            is_error,
            completed,
            ..
        } => {
            let state_label = if !completed {
                "Running"
            } else if *is_error {
                "Failed"
            } else {
                "Done"
            };
            let badge_color = if !completed {
                attention_color()
            } else if *is_error {
                error_color()
            } else {
                running_color()
            };

            let mut card = col()
                .key(key)
                .w_full()
                .padding(space::S3)
                .gap(4.0)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, badge_color.alpha(0.45))
                .child(
                    row()
                        .key("tool-header")
                        .w_full()
                        .center_y()
                        .gap(space::S2)
                        .child(
                            text(format!("Tool · {tool_name}"))
                                .key("tool-name")
                                .font(type_::MONO_CAPTION.mono())
                                .color(t.text)
                                .grow(1.0),
                        )
                        .child(
                            text(state_label)
                                .key("tool-state")
                                .font(type_::MONO_CAPTION.mono())
                                .color(badge_color),
                        ),
                );

            if !summary.is_empty() {
                card = card.child(
                    text(summary.as_str())
                        .key("tool-summary")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            }
            if let Some(out) = output {
                card = card.child(
                    text(out.as_str())
                        .key("tool-output")
                        .font(type_::MONO_CAPTION.mono())
                        .color(if *is_error { error_color() } else { t.text }),
                );
            }
            card
        }
        TranscriptEntry::Approval { request, decision } => {
            let decision_label = match decision {
                None => "Awaiting approval".to_string(),
                Some(ApprovalDecision::ApproveOnce) => "Approved (once)".to_string(),
                Some(ApprovalDecision::ApproveForSession) => "Approved (for Session)".to_string(),
                Some(ApprovalDecision::Deny { reason: Some(r) }) => format!("Denied: {r}"),
                Some(ApprovalDecision::Deny { reason: None }) => "Denied".to_string(),
            };
            let border_col = if decision.is_none() {
                attention_color()
            } else {
                t.card_border
            };

            let mut card = col()
                .key(key)
                .w_full()
                .padding(space::S3)
                .gap(4.0)
                .radius(radius::SM)
                .fill(attention_color().alpha(if decision.is_none() { 0.14 } else { 0.06 }))
                .border(1.0, border_col.alpha(0.75))
                .child(
                    row()
                        .key("approval-header")
                        .w_full()
                        .center_y()
                        .gap(space::S2)
                        .child(
                            text(format!("Approval · {}", request.tool_name))
                                .key("approval-tool")
                                .font(type_::MONO_CAPTION.mono())
                                .color(attention_color())
                                .grow(1.0),
                        )
                        .child(
                            text(decision_label)
                                .key("approval-status")
                                .font(type_::MONO_CAPTION.mono())
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    text(request.summary.as_str())
                        .key("approval-summary")
                        .font(type_::BODY)
                        .color(t.text),
                );

            if let Some(cmd) = &request.command_or_args {
                card = card.child(
                    text(cmd.as_str())
                        .key("approval-command")
                        .font(type_::MONO_CAPTION.mono())
                        .color(t.text_secondary),
                );
            }
            if decision.is_none() {
                if supports_interactive_approvals {
                    let approve_sid = request.session_id.clone();
                    let approve_req = request.id.clone();
                    let approve_sess_sid = request.session_id.clone();
                    let approve_sess_req = request.id.clone();
                    let deny_sid = request.session_id.clone();
                    let deny_req = request.id.clone();

                    card = card.child(
                        row()
                            .key(format!("approval-actions-{}", request.id))
                            .w_full()
                            .gap(space::S2)
                            .child(
                                el().key(format!("approval-approve-{}", request.id))
                                    .role("button")
                                    .label(format!("Approve {}", request.tool_name))
                                    .focusable(true)
                                    .px(space::S3)
                                    .py(space::S1)
                                    .radius(radius::SM)
                                    .fill(running_color().alpha(0.22))
                                    .border(1.0, running_color().alpha(0.75))
                                    .hover(running_color().alpha(0.32))
                                    .on_press(move |state: &mut ScrollAppState| {
                                        state.respond_approval(
                                            &approve_sid,
                                            &approve_req,
                                            ApprovalDecision::ApproveOnce,
                                        );
                                    })
                                    .child(
                                        text("Approve")
                                            .key("approve-label")
                                            .font(type_::LABEL)
                                            .color(t.text),
                                    ),
                            )
                            .child(
                                el().key(format!("approval-approve-session-{}", request.id))
                                    .role("button")
                                    .label(format!("Approve {} for Session", request.tool_name))
                                    .focusable(true)
                                    .px(space::S3)
                                    .py(space::S1)
                                    .radius(radius::SM)
                                    .fill(t.control_track)
                                    .border(1.0, running_color().alpha(0.55))
                                    .hover(t.hover)
                                    .on_press(move |state: &mut ScrollAppState| {
                                        state.respond_approval(
                                            &approve_sess_sid,
                                            &approve_sess_req,
                                            ApprovalDecision::ApproveForSession,
                                        );
                                    })
                                    .child(
                                        text("Approve for Session")
                                            .key("approve-session-label")
                                            .font(type_::LABEL)
                                            .color(t.text),
                                    ),
                            )
                            .child(
                                el().key(format!("approval-deny-{}", request.id))
                                    .role("button")
                                    .label(format!("Deny {}", request.tool_name))
                                    .focusable(true)
                                    .px(space::S3)
                                    .py(space::S1)
                                    .radius(radius::SM)
                                    .fill(error_color().alpha(0.20))
                                    .border(1.0, error_color().alpha(0.75))
                                    .hover(error_color().alpha(0.30))
                                    .on_press(move |state: &mut ScrollAppState| {
                                        state.respond_approval(
                                            &deny_sid,
                                            &deny_req,
                                            ApprovalDecision::Deny { reason: None },
                                        );
                                    })
                                    .child(
                                        text("Deny")
                                            .key("deny-label")
                                            .font(type_::LABEL)
                                            .color(t.text),
                                    ),
                            ),
                    );
                } else {
                    card = card.child(
                        el().key(format!("approval-passive-{}", request.id))
                            .px(space::S2)
                            .py(space::S1)
                            .radius(radius::SM)
                            .fill(attention_color().alpha(0.16))
                            .border(1.0, attention_color().alpha(0.55))
                            .child(
                                text("Awaiting approval · respond in Harness")
                                    .key("passive-label")
                                    .font(type_::MONO_CAPTION.mono())
                                    .color(attention_color()),
                            ),
                    );
                }
            }
            card
        }
        TranscriptEntry::Error { message } => col()
            .key(key)
            .w_full()
            .padding(space::S3)
            .gap(4.0)
            .radius(radius::SM)
            .fill(error_color().alpha(0.16))
            .border(1.0, error_color().alpha(0.70))
            .child(
                text("Error")
                    .key("role")
                    .font(type_::MONO_CAPTION.mono())
                    .color(error_color()),
            )
            .child(
                text(message.as_str())
                    .key("body")
                    .font(type_::BODY)
                    .color(t.text),
            ),
    }
}

fn session_pane_footer(s: &ScrollAppState, session: &Session, accent: Color, t: tok::Theme) -> El {
    let sid = session.summary.id.clone();
    let edit_sid = sid.clone();
    let submit_sid = sid.clone();
    let send_sid = sid.clone();
    let is_resuming = matches!(
        session.summary.status,
        SessionStatus::Idle | SessionStatus::Completed
    );
    let placeholder = if is_resuming {
        "Resume Session with a prompt…"
    } else {
        "Send a follow-up prompt…"
    };
    let send_label = if is_resuming { "Resume" } else { "Send" };

    let input = text_input(s.session_prompt_edit(&sid), type_::BODY)
        .key("session-prompt-input")
        .label("Session prompt")
        .single_line()
        .placeholder(placeholder, t.text_secondary)
        .on_edit(move |state: &mut ScrollAppState| state.session_prompt_edit_mut(&edit_sid))
        .on_submit(move |state: &mut ScrollAppState, _tx: &mut Tx| {
            state.send_session_prompt(&submit_sid);
        });

    let send_btn = el()
        .key("session-prompt-send")
        .role("button")
        .label(format!("{send_label} prompt"))
        .focusable(true)
        .px(space::S3)
        .py(space::S2)
        .radius(radius::SM)
        .fill(accent.alpha(0.24))
        .border(1.0, accent.alpha(0.80))
        .hover(accent.alpha(0.34))
        .on_press(move |state: &mut ScrollAppState| {
            state.send_session_prompt(&send_sid);
        })
        .child(
            text(send_label)
                .key("send-label")
                .font(type_::LABEL)
                .color(t.text),
        );

    let mut footer = col()
        .key("session-pane-footer")
        .w_full()
        .px(16.0)
        .py(space::S2)
        .gap(space::S1)
        .border(1.0, t.card_border)
        .child(
            row()
                .key("session-composer-row")
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    el().key("session-prompt-wrap")
                        .grow(1.0)
                        .px(space::S2)
                        .py(space::S2)
                        .radius(radius::SM)
                        .fill(t.control_track)
                        .border(1.0, t.card_border)
                        .child(input),
                )
                .child(send_btn),
        );

    if let Some(err) = &session.last_error {
        footer = footer.child(
            text(format!("Last error: {err}"))
                .key("session-pane-footer-text")
                .font(type_::MONO_CAPTION.mono())
                .color(error_color()),
        );
    }

    footer
}

/// Interactive composer for launching a new Session directly from a Space's Board.
pub fn new_session_pane(s: &ScrollAppState, accent: Color, t: tok::Theme) -> El {
    let enabled = s.enabled_harnesses();
    let selected_harness = s.new_session_harness();

    let header = row()
        .key("new-session-header")
        .w_full()
        .px(16.0)
        .py(space::S3)
        .center_y()
        .gap(space::S2)
        .border(1.0, t.card_border)
        .child(
            col()
                .key("new-session-heading")
                .grow(1.0)
                .gap(2.0)
                .child(
                    text("New Session")
                        .key("new-session-title")
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text("Pick an enabled Harness, working directory, and initial prompt.")
                        .key("new-session-subtitle")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
        .child(
            el().key("new-session-cancel")
                .role("button")
                .label("Cancel New Session")
                .focusable(true)
                .px(space::S2)
                .py(space::S1)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(|state: &mut ScrollAppState| {
                    state.close_new_session();
                })
                .child(
                    text("Cancel")
                        .key("cancel-label")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );

    let mut harness_row = row().key("new-session-harnesses").w_full().gap(space::S2);
    if enabled.is_empty() {
        harness_row = harness_row.child(
            text("No Harnesses enabled · enable one in Connections.")
                .key("new-session-no-harnesses")
                .font(type_::LABEL)
                .color(attention_color()),
        );
    } else {
        for kind in enabled {
            let is_selected = selected_harness == Some(kind);
            harness_row = harness_row.child(
                el().key(format!("new-session-harness-{}", kind.id()))
                    .role("button")
                    .label(format!("Use {}", kind.display_name()))
                    .checked(is_selected)
                    .focusable(true)
                    .px(space::S3)
                    .py(space::S2)
                    .radius(radius::SM)
                    .fill(if is_selected {
                        accent.alpha(0.22)
                    } else {
                        t.control_track
                    })
                    .border(
                        1.0,
                        if is_selected {
                            accent.alpha(0.80)
                        } else {
                            t.card_border
                        },
                    )
                    .hover(t.hover)
                    .on_press(move |state: &mut ScrollAppState| {
                        state.select_new_session_harness(kind);
                    })
                    .child(
                        text(kind.display_name())
                            .key("harness-label")
                            .font(type_::LABEL)
                            .color(if is_selected {
                                t.text
                            } else {
                                t.text_secondary
                            }),
                    ),
            );
        }
    }

    let cwd_field = col()
        .key("new-session-cwd-group")
        .w_full()
        .gap(4.0)
        .child(
            text("Working directory")
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(
            el().w_full()
                .px(space::S2)
                .py(space::S2)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, t.card_border)
                .child(
                    text_input(s.new_session_cwd_edit(), type_::BODY)
                        .key("new-session-cwd")
                        .label("Working directory")
                        .single_line()
                        .placeholder("/Users/you/project", t.text_secondary)
                        .on_edit(|state: &mut ScrollAppState| state.new_session_cwd_edit_mut()),
                ),
        );

    let prompt_field = col()
        .key("new-session-prompt-group")
        .w_full()
        .gap(4.0)
        .child(
            text("Initial prompt")
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(
            el().w_full()
                .px(space::S2)
                .py(space::S2)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, t.card_border)
                .child(
                    text_input(s.new_session_prompt_edit(), type_::BODY)
                        .key("new-session-prompt")
                        .label("Initial prompt")
                        .single_line()
                        .placeholder("Describe the task to start…", t.text_secondary)
                        .on_edit(|state: &mut ScrollAppState| state.new_session_prompt_edit_mut())
                        .on_submit(|state: &mut ScrollAppState, _tx: &mut Tx| {
                            state.submit_new_session();
                        }),
                ),
        );

    let mut body = col()
        .key("new-session-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(16.0)
        .gap(space::S3)
        .child(
            col()
                .key("new-session-harness-group")
                .w_full()
                .gap(4.0)
                .child(text("Harness").font(type_::LABEL).color(t.text_secondary))
                .child(harness_row),
        )
        .child(cwd_field)
        .child(prompt_field);

    if let Some(err) = s.new_session_error() {
        body = body.child(
            el().key("new-session-error")
                .w_full()
                .padding(space::S2)
                .radius(radius::SM)
                .fill(error_color().alpha(0.16))
                .border(1.0, error_color().alpha(0.70))
                .child(
                    text(err)
                        .key("new-session-error-text")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );
    }

    body = body.child(
        row()
            .key("new-session-actions")
            .w_full()
            .gap(space::S2)
            .child(
                el().key("new-session-submit")
                    .role("button")
                    .label("Start Session")
                    .focusable(true)
                    .px(space::S3)
                    .py(space::S2)
                    .radius(radius::SM)
                    .fill(accent.alpha(0.24))
                    .border(1.0, accent.alpha(0.80))
                    .hover(accent.alpha(0.34))
                    .on_press(|state: &mut ScrollAppState| {
                        state.submit_new_session();
                    })
                    .child(
                        text("Start Session")
                            .key("submit-label")
                            .font(type_::LABEL)
                            .color(t.text),
                    ),
            ),
    );

    col()
        .key("new-session-form")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, accent.alpha(0.45))
        .child(header)
        .child(body)
}
