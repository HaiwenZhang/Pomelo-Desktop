//! Manual update flow. Rendering a button never starts a request.
mod install;
mod release;

use crate::{i18n, workbench::Workbench};
use gpui_kit::{base::Disableable, component::button::Button, *};
pub(crate) use install::{Session, install};
use pomelo_core::i18n::{MessageKey as Key, text};
pub(crate) use release::Package;

pub struct Target(pub WeakEntity<Workbench>);
impl Global for Target {}

#[derive(Clone, Copy)]
enum Phase {
    Checking,
    Confirming,
    Installing,
    Current,
    Failed,
}
impl Global for Phase {}

fn set(phase: Option<Phase>, cx: &mut App) {
    if let Some(phase) = phase {
        cx.set_global(phase);
    } else if cx.has_global::<Phase>() {
        cx.remove_global::<Phase>();
    }
    cx.refresh_windows();
}

pub fn failed(cx: &mut App) {
    set(Some(Phase::Failed), cx);
}

pub fn button(cx: &App) -> Button {
    let (label, busy) = match cx.try_global::<Phase>() {
        Some(Phase::Checking | Phase::Confirming) => (Key::UpdateChecking, true),
        Some(Phase::Installing) => (Key::UpdateInstalling, true),
        Some(Phase::Current) => (Key::UpdateCurrent, false),
        Some(Phase::Failed) => (Key::UpdateRetry, false),
        None => (Key::UpdateCheck, false),
    };
    Button::new("check-update")
        .outline()
        .disabled(busy)
        .label(text(i18n::current(cx), label))
        .on_click(|_, window, cx| start(window, cx))
}

fn start(window: &mut Window, cx: &mut App) {
    if matches!(
        cx.try_global::<Phase>(),
        Some(Phase::Checking | Phase::Confirming | Phase::Installing)
    ) {
        return;
    }
    set(Some(Phase::Checking), cx);
    window
        .spawn(cx, async move |cx| {
            let outcome = run(cx).await;
            let _ = cx.update(|_, cx| match outcome {
                Ok(Some(package)) => {
                    let target = cx.global::<Target>().0.clone();
                    if target
                        .update(cx, |this, cx| this.begin_update(package, cx))
                        .is_err()
                    {
                        failed(cx);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    eprintln!("Update failed: {error:#}");
                    failed(cx);
                }
            });
        })
        .detach();
}

async fn run(cx: &mut AsyncWindowContext) -> anyhow::Result<Option<Package>> {
    let Some(update) = cx
        .background_executor()
        .spawn(async { release::check() })
        .await?
    else {
        cx.update(|_, cx| set(Some(Phase::Current), cx))?;
        return Ok(None);
    };
    let locale = cx.update(|_, cx| {
        set(Some(Phase::Confirming), cx);
        i18n::current(cx)
    })?;
    if !confirm(cx, locale, &update.version).await {
        cx.update(|_, cx| set(None, cx))?;
        return Ok(None);
    }
    cx.update(|_, cx| set(Some(Phase::Installing), cx))?;
    cx.background_executor()
        .spawn(async move { update.download() })
        .await
        .map(Some)
}

async fn confirm(
    cx: &mut AsyncWindowContext,
    locale: pomelo_core::i18n::Locale,
    version: &semver::Version,
) -> bool {
    let title = format!("Pomelo {} → {}", env!("CARGO_PKG_VERSION"), version);
    let answer = cx
        .prompt(
            gpui::PromptLevel::Info,
            &title,
            Some(&text(locale, Key::UpdateConfirm)),
            &[
                gpui::PromptButton::cancel(text(locale, Key::UpdateKeep)),
                gpui::PromptButton::ok(text(locale, Key::UpdateInstall)),
            ],
        )
        .await;
    matches!(answer, Ok(1))
}

#[cfg(test)]
mod tests {
    use super::{Key, confirm, text};
    use std::{cell::Cell, rc::Rc};
    #[gpui::test]
    fn only_explicit_install_accepts_the_prompt(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let locale = pomelo_core::i18n::Locale::SimplifiedChinese;
        for (key, expected) in [(Key::UpdateKeep, false), (Key::UpdateInstall, true)] {
            let result = Rc::new(Cell::new(None));
            let output = result.clone();
            cx.update(|window, cx| {
                window
                    .spawn(cx, async move |cx| {
                        output.set(Some(
                            confirm(cx, locale, &semver::Version::new(1, 2, 3)).await,
                        ));
                    })
                    .detach()
            });
            cx.run_until_parked();
            assert!(cx.has_pending_prompt());
            assert_eq!(result.get(), None);
            cx.simulate_prompt_answer(&text(locale, key));
            cx.run_until_parked();
            assert_eq!(result.get(), Some(expected));
        }
    }
}
