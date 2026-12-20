use std::io;
use std::path::Path;

use fuigo_shell::agent::config::Preset;
use fuigo_shell::util::config::user_config_path;

use crate::app::actions::{Action, PermissionModeKind};
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct PresetsCommand;

impl SlashCommand for PresetsCommand {
    slash_meta! {
        name: "presets",
        description: "List, save or apply a model, effort and permission mode",
        usage: "/presets [N | save N] (1–10)",
        takes_args: true,
        session_scoped: true,
        arg_placeholder: "[N | save N]",
    }

    fn run(&self, ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        let args = args.split_whitespace().collect::<Vec<_>>();
        let valid = |n: &str| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10"
            )
        };
        let slot = match args.as_slice() {
            [] => None,
            [n] if valid(n) => Some(*n),
            ["save", n] if valid(n) => {
                return CommandResult::Action(Action::SavePreset((*n).into()));
            }
            _ => return CommandResult::Error(self.usage().into()),
        };

        // A preset can loosen permissions. Only the user's own file can supply one.
        let text = match std::fs::read_to_string(user_config_path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(_) => return CommandResult::Error("Could not read config.toml.".into()),
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
            return CommandResult::Error("Could not parse config.toml.".into());
        };
        let read = |n: &str| {
            doc.get("presets")?
                .get(n)
                .map(|item| item.clone().try_into::<Preset>())
        };
        let Some(n) = slot else {
            let mut list = String::from("Use /presets save N to save or /presets N to apply.");
            for n in 1..=10 {
                let row = match read(&n.to_string()) {
                    None => "empty".into(),
                    Some(Err(_)) => "invalid preset".into(),
                    Some(Ok(p)) => format!(
                        "{} · {} · {}",
                        p.model,
                        p.effort.as_deref().unwrap_or("model default"),
                        p.permission_mode
                    ),
                };
                list.push_str(&format!("\n{n}  {}", fuigo_tty_utils::untrusted(&row)));
            }
            return CommandResult::Message(list);
        };
        let Some(preset) = read(n) else {
            return CommandResult::Error(format!("Empty preset. Use /presets save {n} first."));
        };
        let invalid = || {
            CommandResult::Error(format!(
                "Check model, effort and permission_mode in [presets.{n}]."
            ))
        };
        let Ok(preset) = preset else { return invalid() };
        let Some(mode) = PermissionModeKind::from_canonical(&preset.permission_mode) else {
            return invalid();
        };
        let Some(model_id) = ctx
            .models
            .available
            .keys()
            .find(|id| id.0.as_ref() == preset.model)
        else {
            return CommandResult::Error(format!(
                "Preset {n} uses an unavailable model. Refresh with /models."
            ));
        };
        let Ok(effort) = preset
            .effort
            .map(|s| ctx.models.resolve_effort_for_model(model_id, &s))
            .transpose()
        else {
            return invalid();
        };
        CommandResult::Action(Action::ApplyPreset {
            model_id: model_id.clone(),
            effort,
            mode,
        })
    }
}

pub(crate) fn save(path: &Path, slot: &str, preset: &Preset) -> io::Result<()> {
    use fuigo_config::fs_atomic::{Edit, edit_locked, stage_atomically_from_existing};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    edit_locked(
        path,
        |bytes| stage_atomically_from_existing(path, bytes, 0o600),
        |current| {
            let invalid = || io::Error::other("Check the presets table in config.toml.");
            let mut doc = crate::config_toml_edit::config_document_for_edit(path, current)
                .ok_or_else(invalid)?;
            let presets = doc.entry("presets").or_insert(toml_edit::table());
            let inline = presets.is_inline_table();
            let presets = presets.as_table_like_mut().ok_or_else(invalid)?;
            if !presets.contains_key(slot) {
                presets.insert(
                    slot,
                    if inline {
                        toml_edit::value(toml_edit::InlineTable::new())
                    } else {
                        toml_edit::table()
                    },
                );
            }
            let table = presets
                .get_mut(slot)
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(invalid)?;
            for (key, value) in [
                ("model", Some(&preset.model)),
                ("effort", preset.effort.as_ref()),
                ("permission_mode", Some(&preset.permission_mode)),
            ] {
                let Some(value) = value else {
                    table.remove(key);
                    continue;
                };
                let mut new = toml_edit::Value::from(value.as_str());
                if let Some(old) = table.get_mut(key) {
                    let old = old.as_value_mut().ok_or_else(invalid)?;
                    *new.decor_mut() = old.decor().clone();
                    *old = new;
                } else {
                    table.insert(key, toml_edit::Item::Value(new));
                }
            }
            Ok(Edit::Replace {
                contents: doc.to_string().into_bytes(),
                value: (),
            })
        },
    )
    .map_err(io::Error::from)
}

#[test]
fn replacing_a_slot_clears_old_effort_and_keeps_unrelated_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let preset = Preset {
        model: "plain".into(),
        effort: None,
        permission_mode: "ask".into(),
    };
    let other = "[presets.2]\nmodel = 'other'\npermission_mode = 'auto'\n";
    std::fs::write(
        &path,
        format!("{other}[presets.1]\nmodel = 'old' # route\neffort = 'high'\nfuture = true\n"),
    )
    .unwrap();
    save(&path, "1", &preset).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(other) && text.contains("# route") && text.contains("future = true"));
    assert!(!text.contains("effort"));
    for malformed in ["[invalid", "presets = false", "[presets]\n1 = false"] {
        std::fs::write(&path, malformed).unwrap();
        assert!(save(&path, "1", &preset).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
    }
}
