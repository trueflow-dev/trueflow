use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{Block as UiBlock, Borders, Paragraph, Wrap};

use crate::commands::mark;
use crate::commands::review::{ReviewRequest, ReviewTarget, resolve_review_request};
use crate::config::{BlockFilters, TrueflowConfig};
use crate::context::TrueflowContext;
use crate::store::ReviewStore;
use crate::vcs;

use super::super::{
    CliReviewRequest, TerminalSession, TuiRunRequest, cli_review_request, execute_mark_for_tui,
    pull_request_cli_requests, resolve_cli_review_request, resolve_pull_request_target_for_tui,
};
use super::relationship_bridge::ProductionRelationshipCoordinator;
use super::{
    DeclarationAppRuntime, DeclarationLayout, DeclarationPane, PreparedDeclarationLaunch,
    declaration_pane_row_height, prepare_declaration_launch, render_declaration_review,
};
use crate::declaration::relationships::WorkspaceTrust;

const EVENT_TICK: Duration = Duration::from_millis(100);

enum RuntimeExit {
    Quit,
    AdvanceScope,
}

pub(in crate::commands::tui) fn run(
    context: &TrueflowContext,
    config: &TrueflowConfig,
    request: &TuiRunRequest<'_>,
) -> Result<()> {
    let repo_root = vcs::git_root_from_workdir()?
        .ok_or_else(|| anyhow!("git repository required for declaration review"))?;
    let mut requests =
        declaration_requests(&repo_root, request.all, request.target, request.since)?;
    let first_request = requests
        .pop_front()
        .context("declaration review produced no launch request")?;
    let mut scope_label = first_request.scope_label;
    let first_launch = prepare_request(context, &repo_root, config, first_request.request)?;

    let mut session = TerminalSession::enter()?;
    let run_result = (|| {
        let mut prepared = first_launch;

        loop {
            let area = session.terminal_mut().size()?;
            let identity = mark::structured_identity_from_workdir();
            let trust = if request.trust_lsp_workspace {
                WorkspaceTrust::TrustedForInvocation
            } else {
                WorkspaceTrust::Untrusted
            };
            let mut relationships =
                ProductionRelationshipCoordinator::new(&prepared, &repo_root, trust)?;
            let mut runtime = DeclarationAppRuntime::new_with_external_persistence(
                prepared,
                identity,
                area.width,
                terminal_pane_row_height(area.height, false),
            )?;
            let has_status = runtime.incomplete_status_text().is_some();

            if has_status {
                runtime.resize(area.width, terminal_pane_row_height(area.height, true));
            }

            let exit = run_runtime(
                context,
                &mut session,
                &mut runtime,
                &mut relationships,
                &scope_label,
                !requests.is_empty(),
            )?;
            relationships.shutdown();

            match exit {
                RuntimeExit::Quit => return Ok(()),
                RuntimeExit::AdvanceScope => {
                    let request = requests
                        .pop_front()
                        .context("declaration scope queue ended unexpectedly")?;
                    scope_label = request.scope_label;
                    prepared = prepare_request(context, &repo_root, config, request.request)?;
                }
            }
        }
    })();
    let restore_result = session.restore();

    match (run_result, restore_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), Err(restore)) => Err(restore),
        (Err(primary), Err(restore)) => Err(anyhow!(
            "{primary:#}\nterminal restore also failed: {restore:#}"
        )),
    }
}

fn declaration_requests(
    repo_root: &Path,
    all: bool,
    target: &[ReviewTarget],
    since: Option<&str>,
) -> Result<VecDeque<CliReviewRequest>> {
    if let Some(pull_request) = resolve_pull_request_target_for_tui(all, target, since)? {
        return pull_request_cli_requests(repo_root, &pull_request);
    }

    let request = cli_review_request(all, target, since, &[], &[])?
        .unwrap_or(resolve_cli_review_request(false, &[], None)?);

    Ok(VecDeque::from([request]))
}

fn prepare_request(
    context: &TrueflowContext,
    repo_root: &Path,
    config: &TrueflowConfig,
    request: ReviewRequest,
) -> Result<PreparedDeclarationLaunch> {
    let store = context.open_store_readonly()?;
    let query = resolve_review_request(
        request,
        BlockFilters::default(),
        config.resolve_scan_options(&store),
    )?;
    let records = store.read_history()?;
    prepare_declaration_launch(repo_root, &query, records)
}

fn run_runtime(
    context: &TrueflowContext,
    session: &mut TerminalSession,
    runtime: &mut DeclarationAppRuntime<super::runtime::ExternalDeclarationPersistence>,
    relationships: &mut ProductionRelationshipCoordinator,
    scope_label: &str,
    has_later_scope: bool,
) -> Result<RuntimeExit> {
    loop {
        while let Some(update) = relationships.poll() {
            let _ = relationships.apply(runtime, update)?;
        }

        session.terminal_mut().draw(|frame| {
            let incomplete_status = runtime.incomplete_status_text();
            let [scope_area, status_area, review_area] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(u16::from(incomplete_status.is_some())),
                Constraint::Min(1),
            ])
            .areas(frame.area());
            frame.render_widget(Paragraph::new(scope_label), scope_area);

            if let Some(status) = incomplete_status {
                frame.render_widget(Paragraph::new(status), status_area);
            }

            if let Some(controller) = runtime.controller() {
                render_declaration_review(frame, review_area, controller);
            } else {
                let text = runtime.visible_text();
                frame.render_widget(
                    Paragraph::new(text)
                        .block(
                            UiBlock::default()
                                .borders(Borders::ALL)
                                .title("Declaration Review"),
                        )
                        .wrap(Wrap { trim: false }),
                    review_area,
                );
            }
        })?;

        if !event::poll(EVENT_TICK)? {
            continue;
        }

        let event = event::read()?;

        match event {
            Event::Resize(width, height) => {
                let has_status = runtime.incomplete_status_text().is_some();
                runtime.resize(width, terminal_pane_row_height(height, has_status));
            }
            Event::Paste(text) => {
                if let Some(controller) = runtime.controller_mut()
                    && controller.is_editing()
                {
                    controller.insert_text(&text);
                }
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let editing = runtime
                    .controller()
                    .is_some_and(|controller| controller.is_editing());

                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                {
                    continue;
                }

                if !editing && key.code == KeyCode::Char('q') {
                    return Ok(RuntimeExit::Quit);
                }

                let request_relationships = !editing
                    && (key.code == KeyCode::Char('o')
                        || (key.code == KeyCode::Enter
                            && runtime.controller().is_some_and(|controller| {
                                matches!(
                                    controller.render_model().layout,
                                    DeclarationLayout::Single {
                                        pane: DeclarationPane::Outline,
                                        ..
                                    }
                                )
                            })));

                if !editing
                    && runtime.is_finished()
                    && has_later_scope
                    && key.code == KeyCode::Char(' ')
                {
                    return Ok(RuntimeExit::AdvanceScope);
                }

                if !editing && !runtime.is_finished() && key.code == KeyCode::Char(' ') {
                    runtime.skip_current()?;
                } else if let Some(controller) = runtime.controller_mut() {
                    controller.handle_key(key.code)?;
                }

                if request_relationships
                    && let Some(declaration_id) = runtime
                        .selected_target()
                        .map(|target| target.declaration.id.clone())
                {
                    let update = relationships.request(&declaration_id)?;
                    let _ = relationships.apply(runtime, update)?;
                }

                let actions = runtime
                    .controller_mut()
                    .map(|controller| controller.take_actions())
                    .unwrap_or_default();
                runtime.submit_actions_with_persistence(actions, |record| {
                    execute_mark_for_tui(
                        || {
                            mark::append_structured_record_with_noninteractive_signing(
                                context, record,
                            )
                        },
                        || session.suspend(|| mark::append_structured_record(context, record)),
                    )
                })?;

                if runtime.is_finished() && has_later_scope {
                    return Ok(RuntimeExit::AdvanceScope);
                }
            }
            _ => {}
        }
    }
}

fn terminal_pane_row_height(terminal_height: u16, has_status_line: bool) -> u16 {
    let review_height = terminal_height
        .saturating_sub(1)
        .saturating_sub(u16::from(has_status_line));

    declaration_pane_row_height(review_height)
}
