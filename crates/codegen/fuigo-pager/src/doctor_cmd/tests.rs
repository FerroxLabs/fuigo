use super::*;
use crate::clipboard::{
    ClipboardDelivery, ClipboardRoute, NativeClipboardPreflight, Osc52Capability,
};
use crate::diagnostics::probes::{
    RuntimeEvidence, TmuxProbeFacts, TmuxProbeResult, WaylandProbeFacts,
};
use crate::diagnostics::{
    ClipboardFacts, ColorFacts, DataControlFact, DiagnosticFacts, DiagnosticFinding, DiagnosticId,
    DiagnosticReport, FindingDisposition, KeyboardFact, ManualRemediation, NewlineFact, ProbeNote,
    ProbeStatus, RuntimeFact,
};
use crate::host::{DisplayServer, HostOs};
use crate::terminal::{
    ByobuBackend, ModifierDelivery, ModifierFate, MultiplexerKind, TerminalContext, TerminalName,
};
use crate::theme::{ThemeKind, color_support::ColorLevel};

fn ssh_wrap_report() -> DiagnosticReport {
    let mut report = healthy_report();
    report.findings.push(DiagnosticFinding {
        id: crate::diagnostics::SSH_WRAP_ID,
        disposition: FindingDisposition::Recommendation,
        message: "Use local SSH wrapping".to_owned(),
        remediation: Some(ManualRemediation {
            fix: crate::diagnostics::SSH_WRAP_ONE_OFF.to_owned(),
            config_path: None,
        }),
        automatic_remediation: Some(crate::diagnostics::ssh_wrap_automatic_remediation()),
        note: None,
    });
    report
}

fn local_terminal() -> TerminalContext {
    TerminalContext {
        brand: TerminalName::Ghostty,
        env_brand: TerminalName::Ghostty,
        ..Default::default()
    }
}

fn ssh_wrap_fix_request(home: &std::path::Path) -> crate::diagnostics::FixRequest {
    crate::diagnostics::FixRequest::new_for_test(
        crate::diagnostics::SSH_WRAP_ID,
        home,
        Some(std::path::PathBuf::from("/bin/bash")),
        None,
        None,
    )
    .unwrap()
}

static TMUX_ROUTE: ClipboardRoute = ClipboardRoute {
    native: true,
    tmux_buffer: true,
    osc52: true,
    osc52_tmux_passthrough: true,
};

static LOCAL_ROUTE: ClipboardRoute = ClipboardRoute {
    native: true,
    tmux_buffer: false,
    osc52: false,
    osc52_tmux_passthrough: false,
};

fn tmux_facts(
    set_clipboard: TmuxProbeResult<String>,
    control_mode: TmuxProbeResult<bool>,
) -> TmuxProbeFacts {
    TmuxProbeFacts {
        version: TmuxProbeResult::Unavailable,
        extended_keys: TmuxProbeResult::Unavailable,
        set_clipboard,
        allow_passthrough_support: TmuxProbeResult::Available(()),
        allow_passthrough: TmuxProbeResult::Available("on".to_owned()),
        control_mode,
        client_features: TmuxProbeResult::Unavailable,
        escape_time: TmuxProbeResult::Unavailable,
    }
}

fn unavailable_tmux_facts() -> TmuxProbeFacts {
    TmuxProbeFacts {
        version: TmuxProbeResult::Unavailable,
        extended_keys: TmuxProbeResult::Unavailable,
        set_clipboard: TmuxProbeResult::Unavailable,
        allow_passthrough_support: TmuxProbeResult::Unavailable,
        allow_passthrough: TmuxProbeResult::Unavailable,
        control_mode: TmuxProbeResult::Unavailable,
        client_features: TmuxProbeResult::Unavailable,
        escape_time: TmuxProbeResult::Unavailable,
    }
}

fn healthy_report() -> DiagnosticReport {
    DiagnosticReport {
        facts: DiagnosticFacts {
            terminal: TerminalName::Ghostty,
            xtversion: RuntimeFact::NoReply,
            multiplexer: MultiplexerKind::Undetected,
            byobu: None,
            ssh: false,
            tmux: crate::diagnostics::TmuxFacts {
                extended_keys: crate::diagnostics::TmuxOptionFact::Unavailable,
                set_clipboard: crate::diagnostics::TmuxOptionFact::Unavailable,
                allow_passthrough_support: crate::diagnostics::TmuxSupportFact::Unavailable,
                allow_passthrough: crate::diagnostics::TmuxOptionFact::Unavailable,
                color_passthrough: crate::diagnostics::TmuxColorPassthrough::Unknown,
            },
            color: ColorFacts {
                level: RuntimeFact::Available(ColorLevel::TrueColor),
                available_themes: ThemeKind::ALL.to_vec(),
                total_themes: ThemeKind::ALL.len(),
            },
            keyboard: None,
            newline: None,
            clipboard: ClipboardFacts {
                native_route: true,
                native_tool: "pbcopy".to_owned(),
                native_preflight: NativeClipboardPreflight::LocalAvailable,
                tmux_route: false,
                osc52_route: false,
                osc52_capability: Osc52Capability::Supported,
                wrap_sink: false,
                display_server: DisplayServer::Unknown,
                container_no_display: false,
                data_control: DataControlFact::NotApplicable,
                delivery: ClipboardDelivery::Confirmed,
                fix: None,
            },
            voice: None,
        },
        findings: Vec::new(),
        probe_notes: Vec::new(),
    }
}

fn mixed_report() -> DiagnosticReport {
    let mut report = healthy_report();
    report.facts.xtversion = RuntimeFact::Available("Ghostty 1.2.3".to_owned());
    report.facts.multiplexer = MultiplexerKind::Tmux;
    report.facts.byobu = Some(ByobuBackend::Tmux);
    report.facts.ssh = true;
    // What a 256-color terminal actually reports with the `terminal` rollout gate on: the three kinds
    // that do not need truecolor out of the six in the catalog (`terminal` is `Reset` plus named ANSI
    // entries, so `requires_truecolor()` is false for it). Matches the `doctor_format_tests` fixture.
    report.facts.color = ColorFacts {
        level: RuntimeFact::Available(ColorLevel::Ansi256),
        available_themes: vec![
            ThemeKind::FuigoNight,
            ThemeKind::FuigoDay,
            ThemeKind::Terminal,
        ],
        total_themes: ThemeKind::ALL.len(),
    };
    report.facts.keyboard = Some(KeyboardFact {
        modifier_delivery: ModifierDelivery::new_for_test(
            ModifierFate::Dropped,
            ModifierFate::Native,
        ),
        os: HostOs::Macos,
    });
    report.facts.newline = Some(NewlineFact::XtermJs {
        terminal: TerminalName::Cursor,
    });
    report.facts.clipboard.tmux_route = true;
    report.facts.clipboard.osc52_route = true;
    report.findings = vec![
        DiagnosticFinding {
            id: DiagnosticId::new("terminal", "tmux-clipboard"),
            disposition: FindingDisposition::Issue,
            message: "OSC 52 clipboard passthrough is disabled".to_owned(),
            remediation: Some(ManualRemediation {
                fix: "set -g set-clipboard on".to_owned(),
                config_path: Some("~/.tmux.conf".to_owned()),
            }),
            automatic_remediation: crate::diagnostics::automatic_remediation_for(
                DiagnosticId::new("terminal", "tmux-clipboard"),
            ),
            note: Some("Reload tmux after editing.".to_owned()),
        },
        DiagnosticFinding {
            id: DiagnosticId::new("terminal", "ssh-wrap"),
            disposition: FindingDisposition::Recommendation,
            message: "Use local SSH wrapping".to_owned(),
            remediation: Some(ManualRemediation {
                fix: "fuigo wrap ssh <host>".to_owned(),
                config_path: None,
            }),
            automatic_remediation: Some(crate::diagnostics::ssh_wrap_automatic_remediation()),
            note: None,
        },
    ];
    report.probe_notes = vec![
        ProbeNote {
            probe: "tmux.version",
            status: ProbeStatus::Unavailable,
            message: None,
        },
        ProbeNote {
            probe: "tmux.extended-keys",
            status: ProbeStatus::Unavailable,
            message: None,
        },
        ProbeNote {
            probe: "tmux.allow-passthrough-support",
            status: ProbeStatus::Unsupported,
            message: None,
        },
        ProbeNote {
            probe: "runtime.fullscreen-active",
            status: ProbeStatus::Unavailable,
            message: None,
        },
        ProbeNote {
            probe: "tmux.control-mode",
            status: ProbeStatus::Error,
            message: Some("server unavailable".to_owned()),
        },
    ];
    report
}

#[test]
fn fake_standalone_facts_compose_through_shared_view() {
    let terminal = TerminalContext {
        brand: TerminalName::Iterm2,
        env_brand: TerminalName::Iterm2,
        multiplexer: MultiplexerKind::Tmux,
        ..Default::default()
    };
    let snapshot = crate::diagnostics::probes::collect_standalone_from(
        &terminal,
        tmux_facts(
            TmuxProbeResult::Available("off".to_owned()),
            TmuxProbeResult::Available(false),
        ),
        WaylandProbeFacts {
            is_wayland: false,
            data_control: TmuxProbeResult::Unavailable,
            wl_copy_available: false,
        },
        "pbcopy",
        TMUX_ROUTE.clone(),
        true,
        HostOs::Macos,
        DisplayServer::Unknown,
        false,
        RuntimeEvidence::Available(ColorLevel::TrueColor),
    );
    // `compose_report`, not `collect_report_with`: the latter also runs the
    // voice probe against the host's real audio devices, and a machine with no
    // microphone (any build container) contributes a second issue that has
    // nothing to do with the facts composed here.
    let report = compose_report(snapshot);

    assert_eq!(report.issue_count(), 1);
    assert!(
        report
            .findings
            .iter()
            .all(|finding| { finding.id != DiagnosticId::new("terminal", "control-mode") })
    );
    assert_eq!(
        report.findings[0].id,
        DiagnosticId::new("terminal", "tmux-clipboard")
    );
}

#[test]
fn standalone_wayland_missing_is_issue_but_no_seats_or_errors_are_not() {
    let terminal = TerminalContext::default();
    for data_control in [
        TmuxProbeResult::Available(false),
        TmuxProbeResult::Unavailable,
        TmuxProbeResult::Error("probe worker died".to_owned()),
    ] {
        let snapshot = crate::diagnostics::probes::collect_standalone_from(
            &terminal,
            unavailable_tmux_facts(),
            WaylandProbeFacts {
                is_wayland: true,
                data_control,
                wl_copy_available: false,
            },
            "arboard",
            LOCAL_ROUTE.clone(),
            false,
            HostOs::Macos,
            DisplayServer::Wayland,
            false,
            RuntimeEvidence::Available(ColorLevel::TrueColor),
        );
        let report = collect_report_with(snapshot);
        let has_issue = report
            .findings
            .iter()
            .any(|finding| finding.id == DiagnosticId::new("terminal", "wayland-data-control"));
        match report.facts.clipboard.data_control {
            DataControlFact::Missing => assert!(has_issue),
            DataControlFact::Unavailable => {
                assert!(!has_issue);
                assert_eq!(
                    report
                        .probe_notes
                        .iter()
                        .find(|note| note.probe == "wayland.data-control")
                        .and_then(|note| note.message.as_deref()),
                    None
                );
            }
            DataControlFact::Error => {
                assert!(!has_issue);
                assert_eq!(
                    report
                        .probe_notes
                        .iter()
                        .find(|note| note.probe == "wayland.data-control")
                        .and_then(|note| note.message.as_deref()),
                    Some("probe worker died")
                );
            }
            other => panic!("unexpected data-control fact: {other:?}"),
        }
    }
}

#[test]
fn human_wayland_error_includes_detail_once() {
    let mut report = healthy_report();
    report.facts.clipboard.native_preflight = NativeClipboardPreflight::Unavailable;
    report.facts.clipboard.display_server = DisplayServer::Wayland;
    report.facts.clipboard.data_control = DataControlFact::Error;
    report.facts.clipboard.delivery = ClipboardDelivery::Failed;
    report.facts.clipboard.fix = Some("/minimal".to_owned());
    report.findings.push(DiagnosticFinding {
        id: crate::diagnostics::CLIPBOARD_DELIVERY_UNAVAILABLE_ID,
        disposition: FindingDisposition::Issue,
        message: "No configured clipboard route can reach the intended clipboard".to_owned(),
        remediation: None,
        automatic_remediation: None,
        note: Some(
            "Each in-app copy is also written to the backup path shown by the operation. Use \
             `/copy <file>` for an explicit file or `/minimal` for terminal-native selection, \
             then check the native clipboard tool reported above."
                .to_owned(),
        ),
    });
    report.probe_notes = vec![ProbeNote {
        probe: "wayland.data-control",
        status: ProbeStatus::Error,
        message: Some("probe worker died".to_owned()),
    }];
    assert_eq!(
        human::format(&report),
        concat!(
            "Fuigo Doctor\n",
            "\n",
            "Environment\n",
            "  · terminal                     Ghostty\n",
            "  ? terminal version             no reply\n",
            "  · multiplexer                  None detected\n",
            "  · ssh                          no\n",
            "  · color                        truecolor\n",
            "  · themes                       all\n",
            "\n",
            "Clipboard\n",
            "  · native                       unavailable\n",
            "  · tmux                         off\n",
            "  · osc 52                       off\n",
            "  · SSH wrap                     off\n",
            "  ? data-control                 error: probe worker died\n",
            "  · status                       unavailable\n",
            "\n",
            "Findings\n",
            "  ! clipboard.delivery-unavailable No configured clipboard route can reach the intended clipboard\n",
            "      Each in-app copy is also written to the backup path shown by the operation. Use `/copy <file>` for an explicit file or `/minimal` for terminal-native selection, then check the native clipboard tool reported above.\n",
            "\n",
            "1 issue, 0 recommendations\n",
        )
    );
}

#[test]
fn standalone_runtime_and_tmux_are_unavailable_without_false_wezterm_finding() {
    let terminal = TerminalContext {
        brand: TerminalName::WezTerm,
        env_brand: TerminalName::WezTerm,
        multiplexer: MultiplexerKind::Tmux,
        ..Default::default()
    };
    let snapshot = crate::diagnostics::probes::collect_standalone_from(
        &terminal,
        unavailable_tmux_facts(),
        WaylandProbeFacts {
            is_wayland: false,
            data_control: TmuxProbeResult::Unavailable,
            wl_copy_available: false,
        },
        "pbcopy",
        LOCAL_ROUTE.clone(),
        true,
        HostOs::Macos,
        DisplayServer::Unknown,
        false,
        RuntimeEvidence::Available(ColorLevel::TrueColor),
    );
    let report = collect_report_with(snapshot);

    assert!(report.findings.iter().all(|finding| {
        finding.id != DiagnosticId::new("terminal", "wezterm-kitty")
            && finding.id != DiagnosticId::new("terminal", "control-mode")
    }));
    assert_eq!(report.facts.xtversion, RuntimeFact::Unavailable);
    assert_eq!(
        report
            .probe_notes
            .iter()
            .filter(|note| note.probe.starts_with("tmux."))
            .map(|note| note.probe)
            .collect::<Vec<_>>(),
        [
            "tmux.version",
            "tmux.extended-keys",
            "tmux.set-clipboard",
            "tmux.allow-passthrough-support",
            "tmux.control-mode",
            "tmux.client-features",
        ]
    );
    let runtime_notes = report
        .probe_notes
        .iter()
        .filter(|note| note.probe.starts_with("runtime."))
        .collect::<Vec<_>>();
    assert_eq!(
        runtime_notes
            .iter()
            .map(|note| (note.probe, note.status))
            .collect::<Vec<_>>(),
        [
            ("runtime.fullscreen-active", ProbeStatus::Unavailable),
            ("runtime.kitty-flags-pushed", ProbeStatus::Unavailable),
            ("runtime.xtversion", ProbeStatus::Unavailable),
        ]
    );
    assert!(
        runtime_notes
            .iter()
            .all(|note| crate::diagnostics::probe_requires_live_tui(note))
    );
    assert!(
        report
            .probe_notes
            .iter()
            .filter(|note| note.probe.starts_with("tmux."))
            .all(|note| !crate::diagnostics::probe_requires_live_tui(note))
    );
}

#[test]
fn human_healthy_fixture_is_exact() {
    assert_eq!(
        human::format(&healthy_report()),
        concat!(
            "Fuigo Doctor\n",
            "\n",
            "Environment\n",
            "  · terminal                     Ghostty\n",
            "  ? terminal version             no reply\n",
            "  · multiplexer                  None detected\n",
            "  · ssh                          no\n",
            "  · color                        truecolor\n",
            "  · themes                       all\n",
            "\n",
            "Clipboard\n",
            "  · native                       local (pbcopy)\n",
            "  · tmux                         off\n",
            "  · osc 52                       off\n",
            "  · SSH wrap                     off\n",
            "  · status                       confirmed\n",
            "\n",
            "0 issues, 0 recommendations\n",
        )
    );
}

#[test]
fn human_mixed_fixture_is_exact() {
    assert_eq!(
        human::format(&mixed_report()),
        concat!(
            "Fuigo Doctor\n",
            "\n",
            "Environment\n",
            "  · terminal                     Ghostty\n",
            "  · terminal version             Ghostty 1.2.3\n",
            "  · multiplexer                  tmux\n",
            "  · byobu                        tmux\n",
            "  · ssh                          yes\n",
            "  · color                        256\n",
            "  · themes                       3/6: fuigonight, fuigoday, terminal\n",
            "  · keyboard                     cmd=dropped, opt=native (OS rescue active)\n",
            "  · newline                      Alt+Enter (Cursor: xterm.js cannot distinguish Shift+Enter)\n",
            "\n",
            "Clipboard\n",
            "  · native                       local (pbcopy)\n",
            "  · tmux                         on\n",
            "  · osc 52                       supported\n",
            "  · SSH wrap                     off\n",
            "  · status                       confirmed\n",
            "\n",
            "Findings\n",
            "  ! terminal.tmux-clipboard      OSC 52 clipboard passthrough is disabled\n",
            "    → Automatic setup: `fuigo doctor fix tmux-clipboard`\n",
            "    → Add `set -g set-clipboard on` to ~/.tmux.conf\n",
            "      Reload tmux after editing.\n",
            "  i terminal.ssh-wrap            Use local SSH wrapping\n",
            "    → Automatic setup: `fuigo doctor fix ssh-wrap`\n",
            "    → One-off: `fuigo wrap ssh <host>`\n",
            "\n",
            "Checks not completed\n",
            "  ? tmux.version                 unavailable\n",
            "  ? tmux.extended-keys           unavailable\n",
            "  ? tmux.allow-passthrough-support unsupported\n",
            "  ? runtime.fullscreen-active    unavailable\n",
            "  ? tmux.control-mode            error: server unavailable\n",
            "\n",
            "Needs a running session\n",
            "  Some checks only run in Fuigo. Start Fuigo and run /doctor.\n",
            "\n",
            "1 issue, 1 recommendation\n",
        )
    );
}

#[test]
fn fix_preview_contains_exact_change_and_caveats() {
    let temp = tempfile::tempdir().unwrap();
    let terminal = local_terminal();
    let plan = crate::diagnostics::plan_fix(
        ssh_wrap_fix_request(temp.path()),
        &ssh_wrap_report(),
        &terminal,
    )
    .unwrap();
    let mut preview = Vec::new();
    write_fix_preview(&plan, &mut preview).unwrap();
    let preview = String::from_utf8(preview).unwrap();
    assert_eq!(preview, crate::diagnostics::format_fix_preview(&plan));
    assert!(preview.contains("File: "));
    assert!(preview.contains(
        "# >>> fuigo doctor >>>\n# >>> terminal.ssh-wrap >>>\nalias ssh='fuigo wrap ssh'"
    ));
    assert!(preview.contains("To use once without changing config: `fuigo wrap ssh <host>`"));
    assert!(preview.contains("Use `command ssh ...` to bypass the alias."));
    assert!(preview.contains("ssh -f"));
    assert!(preview.contains("ControlPersist"));
    assert!(preview.contains("~^Z"));
}

#[test]
fn decline_is_success_and_does_not_write() {
    let temp = tempfile::tempdir().unwrap();
    let terminal = local_terminal();
    let plan = crate::diagnostics::plan_fix(
        ssh_wrap_fix_request(temp.path()),
        &ssh_wrap_report(),
        &terminal,
    )
    .unwrap();
    let mut input = std::io::Cursor::new(b"n\n");
    let mut output = Vec::new();
    apply_fix_plan(
        FixArgs {
            id: Some("ssh-wrap".to_owned()),
            yes: false,
        },
        true,
        &mut input,
        &mut output,
        &terminal,
        plan,
    )
    .unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .ends_with("Fix cancelled.\n")
    );
    assert!(!temp.path().join(".bashrc").exists());
}

#[test]
fn non_tty_without_yes_fails_safely_before_write() {
    let temp = tempfile::tempdir().unwrap();
    let terminal = local_terminal();
    let plan = crate::diagnostics::plan_fix(
        ssh_wrap_fix_request(temp.path()),
        &ssh_wrap_report(),
        &terminal,
    )
    .unwrap();
    let error = apply_fix_plan(
        FixArgs {
            id: Some("terminal.ssh-wrap".to_owned()),
            yes: false,
        },
        false,
        &mut std::io::Cursor::new(Vec::<u8>::new()),
        &mut Vec::new(),
        &terminal,
        plan,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Cannot apply this fix without confirmation")
    );
    assert!(!temp.path().join(".bashrc").exists());
}

#[test]
fn human_incomplete_fixture_is_exact_without_duplicate_probe_rows() {
    let mut report = healthy_report();
    report.facts.xtversion = RuntimeFact::Unavailable;
    report.facts.color.level = RuntimeFact::Unavailable;
    report.facts.color.available_themes.clear();
    report.facts.clipboard.data_control = DataControlFact::Unavailable;
    report.probe_notes = vec![
        ProbeNote {
            probe: "runtime.xtversion",
            status: ProbeStatus::Unavailable,
            message: None,
        },
        ProbeNote {
            probe: "terminal.color",
            status: ProbeStatus::Unavailable,
            message: None,
        },
        ProbeNote {
            probe: "wayland.data-control",
            status: ProbeStatus::Unavailable,
            message: None,
        },
    ];
    assert_eq!(
        human::format(&report),
        concat!(
            "Fuigo Doctor\n",
            "\n",
            "Environment\n",
            "  · terminal                     Ghostty\n",
            "  ? terminal version             unavailable\n",
            "  · multiplexer                  None detected\n",
            "  · ssh                          no\n",
            "  ? color                        unavailable\n",
            "  ? themes                       unavailable\n",
            "\n",
            "Clipboard\n",
            "  · native                       local (pbcopy)\n",
            "  · tmux                         off\n",
            "  · osc 52                       off\n",
            "  · SSH wrap                     off\n",
            "  · status                       confirmed\n",
            "\n",
            "Needs a running session\n",
            "  Some checks only run in Fuigo. Start Fuigo and run /doctor.\n",
            "\n",
            "0 issues, 0 recommendations\n",
        )
    );
}

#[test]
fn json_empty_fixture_pins_null_policy() {
    let mut report = healthy_report();
    report.facts.xtversion = RuntimeFact::Unavailable;
    report.facts.color.level = RuntimeFact::Unavailable;
    report.facts.color.available_themes.clear();
    report.facts.clipboard.data_control = DataControlFact::Unavailable;
    let mut output = Vec::new();
    write_report(&report, true, &mut output).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "schemaVersion": "1",
            "facts": {
                "terminal": {
                    "name": "ghostty",
                    "xtversion": {"status": "unavailable", "value": null}
                },
                "multiplexer": {"kind": "undetected", "byobu": null},
                "ssh": false,
                "color": {
                    "level": {"status": "unavailable", "value": null},
                    "availableThemes": [],
                    "totalThemes": 6
                },
                "keyboard": null,
                "newline": null,
                "clipboard": {
                    "nativeRoute": true,
                    "nativeTool": "pbcopy",
                    "nativePreflight": "local_available",
                    "tmuxRoute": false,
                    "osc52Route": false,
                    "osc52Capability": "supported",
                    "wrapSink": false,
                    "displayServer": "unknown",
                    "containerNoDisplay": false,
                    "dataControl": "unavailable",
                    "delivery": "confirmed",
                    "fix": null
                }
            },
            "findings": [],
            "probeNotes": [],
            "counts": {"issues": 0, "recommendations": 0, "probeNotes": 0}
        })
    );
}

#[test]
fn json_contract_is_structural_stable_ordered_and_ansi_free() {
    let report = mixed_report();
    let mut output = Vec::new();
    write_report(&report, true, &mut output).expect("serialize doctor report");
    let text = String::from_utf8(output).expect("JSON is UTF-8");
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");

    assert_eq!(
        json,
        serde_json::json!({
            "schemaVersion": "1",
            "facts": {
                "terminal": {
                    "name": "ghostty",
                    "xtversion": {"status": "available", "value": "Ghostty 1.2.3"}
                },
                "multiplexer": {"kind": "tmux", "byobu": "tmux"},
                "ssh": true,
                "color": {
                    "level": {"status": "available", "value": "256"},
                    "availableThemes": ["fuigonight", "fuigoday", "terminal"],
                    "totalThemes": 6
                },
                "keyboard": {"cmd": "dropped", "opt": "native", "os": "macos"},
                "newline": {"kind": "xterm_js", "terminalName": "cursor"},
                "clipboard": {
                    "nativeRoute": true,
                    "nativeTool": "pbcopy",
                    "nativePreflight": "local_available",
                    "tmuxRoute": true,
                    "osc52Route": true,
                    "osc52Capability": "supported",
                    "wrapSink": false,
                    "displayServer": "unknown",
                    "containerNoDisplay": false,
                    "dataControl": "not_applicable",
                    "delivery": "confirmed",
                    "fix": null
                }
            },
            "findings": [
                {
                    "id": "terminal.tmux-clipboard",
                    "disposition": "issue",
                    "message": "OSC 52 clipboard passthrough is disabled",
                    "remediation": {
                        "fix": "set -g set-clipboard on",
                        "configPath": "~/.tmux.conf"
                    },
                    "automaticRemediation": {
                        "fixId": "terminal.tmux-clipboard",
                        "command": "fuigo doctor fix terminal.tmux-clipboard"
                    },
                    "note": "Reload tmux after editing."
                },
                {
                    "id": "terminal.ssh-wrap",
                    "disposition": "recommendation",
                    "message": "Use local SSH wrapping",
                    "remediation": {"fix": "fuigo wrap ssh <host>", "configPath": null},
                    "automaticRemediation": {
                        "fixId": "terminal.ssh-wrap",
                        "command": "fuigo doctor fix terminal.ssh-wrap"
                    },
                    "note": null
                }
            ],
            "probeNotes": [
                {"probe": "tmux.version", "status": "unavailable", "message": null},
                {"probe": "tmux.extended-keys", "status": "unavailable", "message": null},
                {"probe": "tmux.allow-passthrough-support", "status": "unsupported", "message": null},
                {"probe": "runtime.fullscreen-active", "status": "unavailable", "message": null},
                {"probe": "tmux.control-mode", "status": "error", "message": "server unavailable"}
            ],
            "counts": {"issues": 1, "recommendations": 1, "probeNotes": 5}
        })
    );
    let issue = text.find("terminal.tmux-clipboard").expect("issue ID");
    let recommendation = text.find("terminal.ssh-wrap").expect("recommendation ID");
    let version = text.find("tmux.version").expect("version probe");
    let extended = text.find("tmux.extended-keys").expect("extended-key probe");
    let unsupported = text
        .find("tmux.allow-passthrough-support")
        .expect("unsupported probe");
    let unavailable = text
        .find("runtime.fullscreen-active")
        .expect("unavailable probe");
    assert!(issue < recommendation);
    assert!(version < extended && extended < unsupported && unsupported < unavailable);
    assert!(!text.contains("\u{1b}"));
    assert!(!text.contains("Fuigo Doctor"));
}

#[test]
fn stable_mapping_tables_are_complete() {
    use super::json::{
        byobu_backend, clipboard_delivery, data_control, display_server, host_os, modifier_fate,
        multiplexer, native_preflight, osc52_capability, terminal_name,
    };

    assert_eq!(
        [
            TerminalName::AppleTerminal,
            TerminalName::Ghostty,
            TerminalName::Iterm2,
            TerminalName::WarpTerminal,
            TerminalName::VsCode,
            TerminalName::Cursor,
            TerminalName::Windsurf,
            TerminalName::Zed,
            TerminalName::WezTerm,
            TerminalName::Kitty,
            TerminalName::Alacritty,
            TerminalName::Rio,
            TerminalName::Foot,
            TerminalName::JetBrains,
            TerminalName::FuigoDesktop,
            TerminalName::Vte,
            TerminalName::Terminator,
            TerminalName::WindowsTerminal,
            TerminalName::Otty,
            TerminalName::Unknown,
        ]
        .map(terminal_name),
        [
            "apple_terminal",
            "ghostty",
            "iterm2",
            "warp",
            "vs_code",
            "cursor",
            "windsurf",
            "zed",
            "wezterm",
            "kitty",
            "alacritty",
            "rio",
            "foot",
            "jetbrains",
            "fuigo_desktop",
            "vte",
            "terminator",
            "windows_terminal",
            "otty",
            "unknown",
        ]
    );
    assert_eq!(
        [
            MultiplexerKind::Tmux,
            MultiplexerKind::Screen,
            MultiplexerKind::Zellij,
            MultiplexerKind::Cmux,
            MultiplexerKind::Herdr,
            MultiplexerKind::Undetected,
        ]
        .map(multiplexer),
        ["tmux", "screen", "zellij", "cmux", "herdr", "undetected"]
    );
    assert_eq!(
        [
            ByobuBackend::Unknown,
            ByobuBackend::Tmux,
            ByobuBackend::Screen
        ]
        .map(byobu_backend),
        ["unknown", "tmux", "screen"]
    );
    assert_eq!(
        [
            DataControlFact::Available,
            DataControlFact::Missing,
            DataControlFact::Unavailable,
            DataControlFact::Error,
            DataControlFact::NotApplicable,
        ]
        .map(data_control),
        [
            "available",
            "missing",
            "unavailable",
            "error",
            "not_applicable"
        ]
    );
    assert_eq!(modifier_fate(ModifierFate::Native), "native");
    assert_eq!(modifier_fate(ModifierFate::Dropped), "dropped");
    assert_eq!(modifier_fate(ModifierFate::Unrecoverable), "unrecoverable");
    assert_eq!(modifier_fate(ModifierFate::Unknown), "unknown");
    assert_eq!(host_os(HostOs::Macos), "macos");
    assert_eq!(host_os(HostOs::Linux), "linux");
    assert_eq!(host_os(HostOs::Windows), "windows");
    assert_eq!(host_os(HostOs::Other), "other");
    assert_eq!(
        [
            NativeClipboardPreflight::Disabled,
            NativeClipboardPreflight::LocalAvailable,
            NativeClipboardPreflight::RemoteOnly,
            NativeClipboardPreflight::Unavailable,
        ]
        .map(native_preflight),
        ["disabled", "local_available", "remote_only", "unavailable"]
    );
    assert_eq!(
        [
            Osc52Capability::Supported,
            Osc52Capability::Unsupported,
            Osc52Capability::Unknown,
        ]
        .map(osc52_capability),
        ["supported", "unsupported", "unknown"]
    );
    assert_eq!(
        [
            ClipboardDelivery::Confirmed,
            ClipboardDelivery::Unverified,
            ClipboardDelivery::Failed,
        ]
        .map(clipboard_delivery),
        ["confirmed", "unverified", "failed"]
    );
    assert_eq!(
        [
            DisplayServer::Quartz,
            DisplayServer::Wayland,
            DisplayServer::X11,
            DisplayServer::Win32,
            DisplayServer::Unknown,
        ]
        .map(display_server),
        ["quartz", "wayland", "x11", "win32", "unknown"]
    );
}

#[test]
fn newline_variant_and_field_mappings_are_stable() {
    for (fact, kind, field, value) in [
        (
            NewlineFact::Vte {
                version: Some("8200".to_owned()),
            },
            "vte",
            "version",
            "8200",
        ),
        (
            NewlineFact::XtermJs {
                terminal: TerminalName::Cursor,
            },
            "xterm_js",
            "terminalName",
            "cursor",
        ),
    ] {
        let mut report = healthy_report();
        report.facts.newline = Some(fact);
        let mut output = Vec::new();
        write_report(&report, true, &mut output).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(json["facts"]["newline"]["kind"], kind);
        assert_eq!(json["facts"]["newline"][field], value);
    }
    let mut report = healthy_report();
    report.facts.newline = Some(NewlineFact::NoKittyKeyboardProtocol);
    let mut output = Vec::new();
    write_report(&report, true, &mut output).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        json["facts"]["newline"],
        serde_json::json!({"kind": "no_kitty_keyboard_protocol"})
    );
}

#[test]
fn clipboard_issue_count_preserves_legacy_reports_without_double_counting_named_findings() {
    let mut report = healthy_report();
    report.facts.clipboard.delivery = ClipboardDelivery::Failed;
    assert_eq!(report.issue_count(), 1, "legacy fact-only report");
    report.findings.push(DiagnosticFinding {
        id: crate::diagnostics::CLIPBOARD_DELIVERY_UNAVAILABLE_ID,
        disposition: FindingDisposition::Issue,
        message: "clipboard unavailable".to_owned(),
        remediation: None,
        automatic_remediation: None,
        note: Some("manual recovery".to_owned()),
    });
    assert_eq!(report.issue_count(), 1, "named finding replaces fact count");
}

#[test]
fn new_named_findings_extend_json_without_schema_changes() {
    let mut report = healthy_report();
    report.facts.clipboard.delivery = ClipboardDelivery::Unverified;
    report.facts.clipboard.fix = Some("fuigo wrap <ssh command> or /minimal".to_owned());
    report.findings.push(DiagnosticFinding {
        id: crate::diagnostics::CLIPBOARD_DELIVERY_UNVERIFIED_ID,
        disposition: FindingDisposition::Issue,
        message: "Clipboard delivery could not be verified across this remote boundary".to_owned(),
        remediation: None,
        automatic_remediation: None,
        note: Some("Run /doctor guidance".to_owned()),
    });

    let mut output = Vec::new();
    write_report(&report, true, &mut output).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json["schemaVersion"], "1");
    assert_eq!(json["facts"]["clipboard"]["delivery"], "unverified");
    assert_eq!(
        json["facts"]["clipboard"]["fix"],
        "fuigo wrap <ssh command> or /minimal"
    );
    assert_eq!(json["findings"][0]["id"], "clipboard.delivery-unverified");
    assert_eq!(json["counts"]["issues"], 1);
}

#[test]
fn output_writer_errors_propagate() {
    struct BrokenWriter;

    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    assert!(write_report(&healthy_report(), false, &mut BrokenWriter).is_err());
    assert!(write_report(&healthy_report(), true, &mut BrokenWriter).is_err());
}

fn hook_info_for_doctor(
    name: &str,
    command: &str,
    state: fuigo_hooks_plugins_types::HookState,
    source: &str,
    reason: Option<&str>,
    fix_hint: Option<&str>,
) -> fuigo_hooks_plugins_types::HookInfo {
    fuigo_hooks_plugins_types::HookInfo {
        name: name.into(),
        event: fuigo_hooks_plugins_types::HookEvent::SessionStart,
        handler_type: fuigo_hooks_plugins_types::HookHandlerType::Command,
        matcher: None,
        command: Some(command.into()),
        url: None,
        timeout_ms: 5000,
        source_dir: "/tmp".into(),
        disabled: false,
        pinned: false,
        removable: false,
        health: fuigo_hooks_plugins_types::HookHealthInfo {
            source: source.into(),
            state,
            reason: reason.map(str::to_owned),
            fix_hint: fix_hint.map(str::to_owned),
        },
        source_file: None,
        prompt_preview: None,
        model: None,
        handler_kind: None,
    }
}

/// 1.0.32 HOOKS-COMPAT: `fuigo doctor` lists each hook with source, event, state, why it is not running, and a fix hint.
#[test]
fn doctor_lists_each_hook_with_state_reason_and_fix_hint() {
    use fuigo_hooks_plugins_types::HookState;
    let text = human::format_hooks_section(&[
        hook_info_for_doctor("a", "node /p/run.mjs", HookState::Ok, "stripe", None, None),
        hook_info_for_doctor(
            "b",
            "node /p/x.mjs",
            HookState::Skipped,
            "claude-mem",
            Some("command not found: node (not on PATH)"),
            Some("Install node or add it to PATH, then reload hooks."),
        ),
        hook_info_for_doctor(
            "c",
            "./check.sh",
            HookState::Failing,
            "global",
            Some("exit 2: boom"),
            Some("Run it by hand."),
        ),
    ]);
    assert_eq!(
        text,
        "\nHooks\n\n  ok       stripe           Session Start          node /p/run.mjs\n  skipped  claude-mem       Session Start          node /p/x.mjs\n           why: command not found: node (not on PATH)\n           fix: Install node or add it to PATH, then reload hooks.\n  failing  global           Session Start          ./check.sh\n           why: exit 2: boom\n           fix: Run it by hand.\n\n  3 hooks: 1 ok, 1 skipped, 1 failing. Turn a hook off or on with /hooks.\n"
    );
    assert_eq!(
        human::format_hooks_section(&[]),
        "",
        "no hooks: the report is unchanged"
    );
}

#[test]
fn row_81_b23_doctor_hook_commands_truncate_by_display_width() {
    use unicode_width::UnicodeWidthStr;
    let command = "界🙂".repeat(40);
    let hooks = [hook_info_for_doctor(
        "wide",
        &command,
        fuigo_hooks_plugins_types::HookState::Ok,
        "local",
        None,
        None,
    )];
    let text = human::format_hooks_section(&hooks);
    let row = text.lines().find(|line| line.contains("界")).unwrap();
    let command = &row[row.find('界').unwrap()..];
    assert!(command.width() <= 60, "{command}");
    assert!(command.ends_with('…'), "{command}");
}

/// W-SEC-13: what the sandbox reports about its own config reaches `sandbox.config_warnings` and the printed report.
#[test]
fn doctor_sandbox_reports_config_warnings() {
    let warning = "sandbox.toml: unknown key netwrk ignored".to_owned();
    let facts = report::collect_sandbox(std::path::Path::new("."), vec![warning.clone()]);
    assert_eq!(facts.config_warnings, vec![warning]);
    let inputs = report::ReportInputs {
        sandbox: facts,
        ..Default::default()
    };
    let out = report::render(&inputs, &report::Sanitizer::from_env());
    assert!(
        out.contains("Sandbox config warning") && out.contains("unknown key netwrk ignored"),
        "{out}"
    );
}

/// R-19: a non-empty warning list shows in doctor JSON as `sandboxWarnings`; an empty one leaves the contract untouched.
#[test]
fn json_sandbox_warnings_appear_only_when_non_empty() {
    let report = mixed_report();
    let mut out = Vec::new();
    write_report_with(&report, true, &["unknown key netwrk".to_owned()], &mut out).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        json["sandboxWarnings"],
        serde_json::json!(["unknown key netwrk"])
    );
    let mut clean = Vec::new();
    write_report_with(&report, true, &[], &mut clean).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&clean).unwrap();
    assert!(json.get("sandboxWarnings").is_none());
}

/// W-CLI-38: the diagnostic ZIP holds the report and the redacted trace, nothing else, and only the owner can read it.
#[test]
fn doctor_zip_contains_report_and_redacted_trace_only() {
    const SENT: &str = "fuigo-wcli38-SYNTH-diag-zip-key-01";
    let _registry = crate::test_util::sent_credentials_lock();
    fuigo_telemetry::sent_credentials::record(SENT);
    let tmp = tempfile::tempdir().unwrap();
    let session = tmp.path().join("sess-zip");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(
        session.join("updates.jsonl"),
        format!("{}\n", serde_json::json!({"output": format!("key {SENT}")})),
    )
    .unwrap();
    let trace = crate::trace_cmd::build_session_tar(
        &session,
        "sess-zip",
        &fuigo_shell::agent::config::Config::default(),
    )
    .unwrap();

    let path =
        write_diagnostic_zip(&tmp.path().join("diagnostics"), "# report\n", Some(&trace)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    assert_eq!(names, ["report.md", "trace.tar.gz"]);
    let mut report_md = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("report.md").unwrap(), &mut report_md).unwrap();
    assert_eq!(report_md, "# report\n");
    let mut packed = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name("trace.tar.gz").unwrap(), &mut packed).unwrap();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&packed[..]));
    let mut saw_updates = false;
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
        let text = String::from_utf8_lossy(&data);
        assert!(!text.contains(SENT), "the trace carries the key: {text}");
        saw_updates |= entry.path().unwrap().ends_with("updates.jsonl");
    }
    assert!(
        saw_updates,
        "control: the session's records are in the trace"
    );
}

fn zip_summary(
    id: &str,
    updated: &str,
    kind: Option<&str>,
    messages: usize,
    title: &str,
) -> fuigo_shell::session::persistence::Summary {
    serde_json::from_value(serde_json::json!({
        "info": {"id": id, "cwd": "/work"},
        "session_summary": title,
        "created_at": updated,
        "updated_at": updated,
        "num_messages": messages,
        "current_model_id": "m",
        "session_kind": kind,
    }))
    .unwrap()
}

/// R-26: a recent headless run beats an older interactive session.
#[test]
fn zip_session_pick_prefers_recent_headless_over_older_interactive() {
    let old = zip_summary("old", "2026-12-01T10:00:00Z", None, 4, "chat");
    let run = zip_summary("run", "2026-12-02T10:00:00Z", Some("headless"), 2, "-p run");
    let picked = pick_zip_session(vec![old, run]).unwrap();
    assert_eq!(picked.info.id.to_string(), "run");
}

/// R-26: a newer empty husk is skipped; equal times pick the smaller id like startup.
#[test]
fn zip_session_pick_skips_unused_husk_and_breaks_ties_by_id() {
    let real = zip_summary("real", "2026-12-01T10:00:00Z", None, 4, "chat");
    let husk = zip_summary("husk", "2026-12-03T10:00:00Z", None, 0, "");
    assert_eq!(
        pick_zip_session(vec![real.clone(), husk.clone()])
            .unwrap()
            .info
            .id
            .to_string(),
        "real"
    );
    assert!(pick_zip_session(vec![husk]).is_none());
    let twin = zip_summary("aaa", "2026-12-01T10:00:00Z", None, 1, "x");
    assert_eq!(
        pick_zip_session(vec![real, twin])
            .unwrap()
            .info
            .id
            .to_string(),
        "aaa"
    );
}

/// R-26: a second `--zip` in the same second gets its own file.
#[test]
fn zip_twice_in_one_second_gets_unique_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("diagnostics");
    let paths: Vec<_> = (0..3)
        .map(|_| write_diagnostic_zip(&dir, "# report\n", None).unwrap())
        .collect();
    let unique: std::collections::HashSet<_> = paths.iter().collect();
    assert_eq!(unique.len(), 3, "{paths:?}");
}
