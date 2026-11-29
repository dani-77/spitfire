/// A `spitfire.rule({ app_id = "...", floating = true, centered = true,
/// hide_from_capture = true, workspace = n })` rule.
///
/// `floating`: windows whose `app_id` matches the rule are left out of the
/// tiling order entirely (the layout engine never touches their geometry).
/// `centered`: only meaningful alongside `floating` — the window is placed
/// in the middle of the output's usable area the first time it maps,
/// instead of wherever `place_new_window`'s cascade would have put it.
/// `hide_from_capture`: the window is skipped entirely (not composited at
/// all, leaving whatever's behind it — wallpaper, another window) in
/// `wlr-screencopy` captures, while staying fully visible on the real
/// screen — see `crate::screencopy`'s use of this via `render::
/// output_elements`'s `hidden_windows` param. A privacy flag for a window
/// with sensitive on-screen content (a password manager, a DM) that you
/// still want visible to you but never in a screenshot/recording/share.
/// `workspace = n` (1-based, matching `spitfire.workspace.focus`/
/// `move_window`): the window is moved to workspace `n` the moment it
/// first maps (same point `center_if_ruled` runs at), without switching
/// the view there — same dwm-style "it leaves, you stay put" convention as
/// `spitfire.workspace.move_window(n)`, which this reuses via
/// `SpitfireState::move_window_to_workspace`. `None`/absent leaves the
/// window on whichever workspace was active when it opened.
/// `blur = true`: a frosted-glass "blur-behind" backdrop is rendered right
/// behind this window's own content, every frame it's visible — meant for
/// windows with real per-pixel alpha in their own buffer (a terminal with
/// `background_opacity`/`opacity` set, a launcher) so whatever's behind
/// them reads as blurred rather than sharp through the translucent parts.
/// Unconditional, not alpha-detected: an opaque window with `blur = true`
/// just never shows it (nothing of the backdrop is visible through zero
/// translucent pixels) — see `crate::blur`'s doc comment for the whole
/// pipeline and `spitfire.blur.radius`, the one global strength knob.
/// Real screen only — a `wlr-screencopy`/`ext-image-copy-capture-v1`
/// capture currently renders this window as if `blur` were unset (see
/// `crate::blur`'s doc comment).
/// `backdrop = false`: no opaque fill behind this window. spitfire paints
/// one behind every window so accidental translucency (a client marking
/// only part of its buffer opaque) doesn't show the desktop through; a
/// terminal with its own `opacity` set wants exactly that, so this lets it
/// show what's behind it, sharp, as other compositors do.
#[derive(Debug, Clone, Default)]
pub struct WindowRule {
    pub app_id: Option<String>,
    pub floating: bool,
    pub centered: bool,
    pub hide_from_capture: bool,
    pub workspace: Option<usize>,
    pub blur: bool,
    pub no_backdrop: bool,
}

impl WindowRule {
    /// `None` in `app_id` acts as a universal pattern (matches every
    /// window) — only useful for app_id-less rules that touch something
    /// else; that's never the case yet, but this stays ready for it.
    pub fn matches(&self, app_id: Option<&str>) -> bool {
        match (&self.app_id, app_id) {
            (Some(pattern), Some(actual)) => pattern == actual,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_app_id() {
        let rule = WindowRule {
            app_id: Some("pavucontrol".into()),
            floating: true,
            centered: false,
            hide_from_capture: false,
            workspace: None,
            blur: false,
            no_backdrop: false,
        };
        assert!(rule.matches(Some("pavucontrol")));
        assert!(!rule.matches(Some("foot")));
        assert!(!rule.matches(None));
    }

    #[test]
    fn rule_without_app_id_matches_everything() {
        let rule = WindowRule {
            app_id: None,
            floating: true,
            centered: false,
            hide_from_capture: false,
            workspace: None,
            blur: false,
            no_backdrop: false,
        };
        assert!(rule.matches(Some("anything")));
        assert!(rule.matches(None));
    }

    #[test]
    fn hide_from_capture_defaults_off() {
        assert!(!WindowRule::default().hide_from_capture);
    }

    #[test]
    fn blur_defaults_off() {
        assert!(!WindowRule::default().blur);
    }

    #[test]
    fn workspace_defaults_unset() {
        assert_eq!(WindowRule::default().workspace, None);
    }
}
