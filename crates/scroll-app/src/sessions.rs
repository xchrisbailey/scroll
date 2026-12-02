use rune::tok::{self, radius, space, type_};
use rune::{Color, El, ScrollSpec, col, el, oklch, row, text};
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

/// Read-only Session Pane displaying live structured transcript, tool calls,
/// approval requests, status, and errors. Structured into header / transcript / footer
/// sections so interactive controls (prompt composer, Cancel/Stop, Approve/Deny) can
/// plug in cleanly in follow-up work.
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
        .child(session_pane_transcript(session, t))
        .child(session_pane_footer(session, t))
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

fn session_pane_transcript(session: &Session, t: tok::Theme) -> El {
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
            list = list.child(transcript_entry_card(idx, entry, t));
        }
    }

    list
}

fn transcript_entry_card(idx: usize, entry: &TranscriptEntry, t: tok::Theme) -> El {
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

fn session_pane_footer(session: &Session, t: tok::Theme) -> El {
    let status_note = if let Some(err) = &session.last_error {
        format!("Last error: {err}")
    } else {
        format!(
            "Read-only live view · Session {}",
            session.summary.id.as_str()
        )
    };

    row()
        .key("session-pane-footer")
        .w_full()
        .px(16.0)
        .py(space::S2)
        .center_y()
        .border(1.0, t.card_border)
        .child(
            text(status_note)
                .key("session-pane-footer-text")
                .font(type_::MONO_CAPTION.mono())
                .color(t.text_secondary),
        )
}
