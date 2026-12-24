//! `/provider`: point a model at a third-party provider using a key already in
//! the environment.
//!
//! # Why this is not `/model`
//!
//! `/model` switches between models Fuigo already knows about. `/provider`
//! writes configuration: a `[model_providers.<id>]` table describing how to
//! reach a vendor, and a `[model.<key>]` table binding one model to it.
//!
//! Both halves are required. Writing the provider table alone arms nothing —
//! `resolve_model_list` iterates `[model.*]` entries and looks up
//! `model_provider` there, so a provider nothing references is inert
//! configuration.
//!
//! # Where its model list comes from
//!
//! The provider's own `GET {base_url}/models`, asked for when the user names a
//! provider and no model. Fuigo has no catalogue for a third-party vendor and
//! never invents model ids: a provider that lists none (Vertex AI, Bedrock's
//! runtime endpoint) is said to list none, and the user names the model.
//!
//! # Why the key is never written
//!
//! Only the environment VARIABLE NAME goes into `config.toml`; the secret stays
//! in the environment. That is a property of what this command writes, not of
//! the file it writes into: `[model.<key>].api_key` is a supported field, so a
//! `config.toml` may already hold a credential someone else put there. Treat
//! the file as secret-bearing — this command rewrites the whole of it.
//!
//! # Reachability
//!
//! This is a pager-local builtin. The model-authored slash path
//! (`fuigo-shell`'s `slash_authority::resolve`) can only resolve entries in the
//! shell's own `BUILTIN_COMMANDS` table, which this is not in, so a command
//! that rewrites provider and credential routing cannot be invoked by prompt
//! injection. The name is also reserved in `PAGER_COMMAND_KEYS` so a skill
//! cannot claim it and become model-invocable under the same spelling.

use std::path::{Path, PathBuf};

use agent_client_protocol as acp;
use fuigo_shell::agent::config::Config;
use fuigo_shell::agent::key_discovery::{self, Provider};
use fuigo_shell::agent::model_providers::ModelProviderConfig;
use fuigo_shell::auth::key_models::{self, FetchError};
use fuigo_shell::auth::provider_status::ProviderStatus;
use fuigo_shell::auth::subscription::SubscriptionProvider;
use indexmap::IndexMap;

use crate::provider_config_edit::{
    ProviderCredential, ProviderWrite, ProviderWriteOutcome, bind_model_at, set_endpoint_at,
    write_provider_at,
};
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

pub struct ProviderCommand;

impl SlashCommand for ProviderCommand {
    slash_meta! {
        name: "provider",
        description: "Route a model through a third-party provider",
        usage: "/provider [<provider> [<model-id> | <base-url> [ENV_VAR]]]",
        takes_args: true,
        // Writing config is not session state, and the welcome screen is
        // exactly where someone sets this up before starting work.
        offered_when_session_less: true,
        arg_placeholder: "<provider> [<model-id> | <base-url>]",
    }

    fn run(&self, ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        // Before anything that could repeat an argument (R-221 (2)).
        if SecretDetector::load().hits_any(args) {
            return CommandResult::Error(
                "Nothing was done: that looks like a key. Put a key in an environment variable and give \
                 /provider the variable's NAME. Now that it was typed here, consider replacing the key."
                    .into(),
            );
        }
        let mut parts = args.split_whitespace();
        let Some(id) = parts.next() else {
            return CommandResult::Message(list_providers());
        };
        // A subscription is a provider too: `chatgpt-subscription` / `grok-subscription` bind a
        // signed-in account's model with no TOML.
        if let Some(subscription) = SubscriptionProvider::from_provider_slug(id) {
            let model = parts.next();
            if parts.next().is_some() {
                return CommandResult::Error(format!("Usage: /provider {id} [model-id]"));
            }
            return bind_subscription_model(
                ctx,
                &ProviderStatus::current(false),
                subscription,
                model,
            );
        }
        let (config, user) = match configured() {
            Ok(read) => read,
            Err(message) => return CommandResult::Error(message),
        };
        let rest: Vec<&str> = parts.collect();
        let op = match plan(id, &rest, &config.model_providers, |name| {
            std::env::var(name).ok()
        }) {
            Ok(op) => op,
            Err(message) => return CommandResult::Error(message),
        };
        // A change here would only shadow half of an entry the administrator set.
        let in_user_file = user
            .get("model_providers")
            .and_then(|p| p.get(id))
            .is_some();
        if matches!(op, ProviderOp::Endpoint { .. })
            && config.model_providers.contains_key(id)
            && !in_user_file
        {
            return CommandResult::Error(format!(
                "Nothing was written. [model_providers.{id}] comes from your administrator's \
                 configuration, so its address is not yours to change."
            ));
        }
        request_write(id, op)
    }
}

/// Every connection, read from the one status source `/login`, `/model` and the welcome screen share.
fn list_providers() -> String {
    let mut out = ProviderStatus::current(false).provider_list_text();
    match configured() {
        Ok((config, _)) if !config.model_providers.is_empty() => {
            let ids: Vec<&str> = config.model_providers.keys().map(String::as_str).collect();
            out.push_str(&format!("\nIn your config.toml: {}\n", ids.join(", ")));
        }
        Ok(_) => {}
        Err(message) => out.push_str(&format!("\n{message}\n")),
    }
    out.push_str(
        "\nUsage: /provider <provider> [<model-id> | <base-url> [ENV_VAR]]\n\
         With no model: shows the entry and the models the provider offers. With an address: \
         adds the provider, or changes the address of one you have.\n\
         Gateways: /provider gateway <base-url> [ENV_VAR]. \
         Vertex AI: /provider vertex <model-id> <project> <location>. \
         Amazon Bedrock: /provider bedrock <model-id> <region>.\n\
         For a provider key, writes [model_providers.<provider>] and binds <model-id> to it. \
         The API key itself is never written to config.toml: only the name of \
         the environment variable it lives in.\n\
         For a subscription: /provider grok-subscription [model-id] lists the account's models \
         or switches to one. Sign in with /login.\n",
    );
    out
}

/// `/provider chatgpt-subscription|grok-subscription [model-id]`. No model lists the account's models;
/// a model switches to it (and saves it as the default) through the same path as `/model`.
/// The model must be one the account's own model list returned: Fuigo never invents an id.
fn bind_subscription_model(
    ctx: &CommandExecCtx,
    status: &ProviderStatus,
    subscription: SubscriptionProvider,
    model: Option<&str>,
) -> CommandResult {
    let label = subscription.label();
    let slug = subscription.provider_slug();
    let Some(signed_in) = status.subscription(subscription) else {
        return CommandResult::Error(format!("{label}: not signed in: /login"));
    };
    let Some(model) = model else {
        if signed_in.model_ids.is_empty() {
            return CommandResult::Message(format!(
                "{label} (signed in): the model list has not been fetched yet. \
                 It refreshes when Fuigo starts, or run `fuigo models --provider {}`.",
                subscription.name()
            ));
        }
        return CommandResult::Message(format!(
            "{label} (signed in) models, best first:\n  {}\n\nPick one: /provider {slug} <model-id>",
            signed_in.model_ids.join("\n  ")
        ));
    };
    if !signed_in.model_ids.iter().any(|id| id == model) {
        return CommandResult::Error(format!(
            "{model} is not in the {label} model list. Run /provider {slug} to see it."
        ));
    }
    match ctx
        .models
        .resolve_by_name_or_id(&subscription.model_key(model))
    {
        Some(id) => CommandResult::Action(crate::app::actions::Action::SetDefaultModel(id)),
        None => CommandResult::Error(format!(
            "{model} is not in this session's model list yet. Restart Fuigo to pick up the {label} models."
        )),
    }
}

/// What `/provider` writes for an endpoint Fuigo knows the protocol of.
#[derive(Debug, Clone)]
pub(crate) struct Preset {
    base_url: String,
    /// Environment VARIABLE NAME. `None` asks `gcloud` for a token through command auth (Vertex).
    env_key: Option<String>,
    api_backend: &'static str,
    auth_scheme: &'static str,
    extra_headers: &'static [(&'static str, &'static str)],
    max_completion_tokens: Option<u32>,
}

/// On Windows `gcloud` is a `.cmd` file, which is not found by its bare name.
const GCLOUD: &str = if cfg!(windows) {
    "gcloud.cmd"
} else {
    "gcloud"
};
const GCLOUD_ARGS: &[&str] = &["auth", "print-access-token"];
/// Google access tokens live for an hour.
const GCLOUD_TOKEN_TTL_SECS: i64 = 3000;
/// The variable AWS documents for an Amazon Bedrock API key.
const BEDROCK_KEY_VAR: &str = "AWS_BEARER_TOKEN_BEDROCK";

impl Preset {
    fn of(provider: &Provider, env_key: &str) -> Self {
        Self {
            base_url: provider.base_url.to_owned(),
            env_key: Some(env_key.to_owned()),
            api_backend: provider.api_backend,
            auth_scheme: provider.auth_scheme,
            extra_headers: provider.extra_headers,
            max_completion_tokens: provider.max_completion_tokens,
        }
    }

    fn openai_compatible(base_url: String, env_key: Option<String>) -> Self {
        Self {
            base_url,
            env_key,
            api_backend: "chat_completions",
            auth_scheme: "bearer",
            extra_headers: &[],
            max_completion_tokens: None,
        }
    }

    fn write<'a>(&'a self, id: &'a str, models: &'a [&'a str]) -> ProviderWrite<'a> {
        ProviderWrite {
            id,
            base_url: &self.base_url,
            credential: self.env_key.as_deref().map_or(
                ProviderCredential::Command {
                    command: GCLOUD,
                    args: GCLOUD_ARGS,
                    token_ttl_secs: GCLOUD_TOKEN_TTL_SECS,
                },
                ProviderCredential::EnvKey,
            ),
            api_backend: Some(self.api_backend),
            auth_scheme: Some(self.auth_scheme),
            extra_headers: self.extra_headers,
            max_completion_tokens: self.max_completion_tokens,
            models,
        }
    }
}

/// What one `/provider` command does once its arguments are checked.
#[derive(Debug, Clone)]
pub(crate) enum ProviderOp {
    /// Write a known provider's entry and bind the model to it.
    Preset { preset: Preset, model_id: String },
    /// Bind the model to the entry the user already has.
    Bind { model_id: String },
    /// Point the entry at the base URL the user typed, creating the entry if it is new.
    Endpoint { preset: Preset, env_key_typed: bool },
    /// Show the entry. Writes nothing.
    Show,
}

type Providers = IndexMap<String, ModelProviderConfig>;

/// The configuration every `/provider` decision reads: the user's and the administrator's layers. A project folder is
/// not one of them, so it can neither add a provider nor a credential command.
fn configured() -> Result<(Config, toml::Value), String> {
    let (effective, user) = fuigo_shell::util::config::load_effective_config_and_user_layer()
        .map_err(|_| {
            let path = user_config_path();
            match std::fs::read_to_string(&path) {
                Ok(text) if toml::from_str::<toml::Table>(&text).is_err() => {
                    unparseable_message(&path)
                }
                _ => "Could not read the configuration.".to_owned(),
            }
        })?;
    let config = Config::new_from_toml_cfg(&effective)
        .map_err(|_| "Could not read the model settings in config.toml.".to_owned())?;
    Ok((config, user))
}

fn set_in(env: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    env(name).is_some_and(|v| !v.trim().is_empty())
}

/// Decide what `/provider <id> <rest...>` does. Reads only its arguments, so tests need no environment.
fn plan(
    id: &str,
    rest: &[&str],
    providers: &Providers,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ProviderOp, String> {
    let entry = providers.get(id);
    let built_in = key_discovery::PROVIDERS.iter().find(|p| p.id == id);
    if let Some(provider) = built_in.filter(|p| p.applies_to_configured_endpoint) {
        return Err(configured_endpoint_message(provider));
    }
    let is_url = |arg: &str| arg.contains("://");
    match *rest {
        [url] if is_url(url) => plan_endpoint(id, url, None, entry, built_in, &env),
        [url, name] if is_url(url) => plan_endpoint(id, url, Some(name), entry, built_in, &env),
        [] if entry.is_some() => Ok(ProviderOp::Show),
        _ if id == "gateway" && entry.is_none() => Err(format!(
            "Usage: /provider gateway <base-url> [ENV_VAR]\n\
             ENV_VAR is the variable that holds the gateway's key ({} if left out).",
            default_env_var(id)
        )),
        [] | [_] if entry.is_none() && built_in.is_some() => {
            let Some(provider) = built_in else {
                return Err(unknown_provider());
            };
            let Some(env_key) = env_var_for(provider, &env) else {
                return Err(no_key_message(provider));
            };
            Ok(match rest.first() {
                None => ProviderOp::Show,
                Some(model) => ProviderOp::Preset {
                    preset: Preset::of(provider, env_key),
                    model_id: (*model).to_owned(),
                },
            })
        }
        [model] if entry.is_some() => {
            // A built-in entry on its vendor's own variable keeps the wizard's whole-pair rules.
            if let Some(provider) = built_in
                && entry.is_some_and(|e| uses_standard_key(e, provider))
            {
                let Some(env_key) = env_var_for(provider, &env) else {
                    return Err(no_key_message(provider));
                };
                return Ok(ProviderOp::Preset {
                    preset: Preset::of(provider, env_key),
                    model_id: model.to_owned(),
                });
            }
            // With no address of its own the entry's credential would go to the default endpoint.
            if entry.is_some_and(|e| e.base_url.as_deref().is_none_or(|u| u.trim().is_empty())) {
                return Err(format!(
                    "Nothing was written. [model_providers.{id}] has no base_url. Set it with \
                     /provider {id} <base-url>."
                ));
            }
            Ok(ProviderOp::Bind {
                model_id: model.to_owned(),
            })
        }
        _ if entry.is_none() && id == "vertex" => plan_vertex(rest, &env),
        _ if entry.is_none() && id == "bedrock" => plan_bedrock(rest, &env),
        [..] if entry.is_some() || built_in.is_some() => Err(format!(
            "Usage: /provider {id} [<model-id> | <base-url> [ENV_VAR]]"
        )),
        _ => Err(unknown_provider()),
    }
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The one answer to "is this word of a `/provider` line a secret?", for the parser, its messages and the prompt history
/// (R-237 (2)). It holds the secrets this machine knows, compares, and never prints or logs one: it has no `Debug`.
struct SecretDetector {
    known: std::collections::HashSet<String>,
}

impl SecretDetector {
    /// A shorter value is a placeholder, or a word that may be typed for other reasons.
    const SHORTEST: usize = 8;

    fn load() -> Self {
        let config = fuigo_shell::util::config::load_effective_config_and_user_layer()
            .map_or_else(|_| toml::Table::new().into(), |(effective, _)| effective);
        Self::new(&config, &process_env)
    }

    /// The credentials stored in `config`, and the values of the variables it names and of those Fuigo knows.
    fn new(config: &toml::Value, env: &impl Fn(&str) -> Option<String>) -> Self {
        let (mut stored, mut vars) = (Vec::new(), vec![BEDROCK_KEY_VAR.to_owned()]);
        for name in key_discovery::PROVIDERS.iter().flat_map(|p| p.env_vars) {
            vars.push((*name).to_owned());
        }
        collect_credentials(config, "", &mut stored, &mut vars);
        stored.extend(vars.iter().filter_map(|name| env(name)));
        let ordinary = ordinary_words(config);
        Self {
            known: stored
                .iter()
                .map(|secret| secret.trim())
                .filter(|secret| secret.chars().count() >= Self::SHORTEST)
                .filter(|secret| !ordinary.contains(*secret) && !is_plain_address(secret))
                .map(str::to_owned)
                .collect(),
        }
    }

    fn hits_any(&self, args: &str) -> bool {
        args.split_whitespace().any(|word| self.hits(word))
    }

    /// A known secret, a vendor's key shape, or a long run of letters and digits with no word break.
    fn hits(&self, word: &str) -> bool {
        let shaped = word.len() >= 20
            && key_discovery::PROVIDERS
                .iter()
                .filter_map(|p| p.key_prefix)
                .chain(["ABSK", "bedrock-api-key-"])
                .any(|prefix| word.starts_with(prefix));
        let opaque = word.len() >= 32
            && word.chars().all(|c| c.is_ascii_alphanumeric())
            && word.chars().any(|c| c.is_ascii_digit());
        self.known.contains(word)
            // An address may carry one inside.
            || (word.contains("://") && self.known.iter().any(|k| word.contains(k.as_str())))
            || shaped
            || opaque
            || fuigo_secrets::redact_credential_shapes(word).as_ref() != word
    }
}

/// Names that are never a secret, wherever the configuration says them: the providers, and the models they listed.
fn ordinary_words(config: &toml::Value) -> std::collections::HashSet<String> {
    let configured = config
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|providers| providers.keys().map(String::as_str));
    let ids: Vec<&str> = key_discovery::PROVIDERS
        .iter()
        .map(|p| p.id)
        .chain(["gateway", "vertex", "bedrock"])
        .chain(configured)
        .collect();
    let listed = fuigo_dirs::resolve_fuigo_home()
        .into_iter()
        .flat_map(|home| {
            ids.iter()
                .flat_map(move |id| key_models::cached_model_ids(&home, id))
                .collect::<Vec<_>>()
        });
    ids.iter()
        .map(|id| (*id).to_owned())
        .chain(listed)
        .collect()
}

/// A URL that carries no user or password.
fn is_plain_address(value: &str) -> bool {
    value.contains("://")
        && url::Url::parse(value).is_ok_and(|u| u.username().is_empty() && u.password().is_none())
}

/// Walk a configuration: every string that is stored as a credential goes to `stored`, every variable named as one to
/// `vars`. `table` is the key of the table being read.
fn collect_credentials(
    value: &toml::Value,
    table: &str,
    stored: &mut Vec<String>,
    vars: &mut Vec<String>,
) {
    let Some(entries) = value.as_table() else {
        return;
    };
    for (key, value) in entries {
        let names_a_variable = key == "env_key" || table == "env_http_headers";
        // A setting such as an MCP server's `env` counts only under a name that says credential.
        let holds_a_credential = matches!(table, "extra_headers" | "headers" | "query_params")
            || fuigo_secrets::at_rest::is_secret_env_name(key);
        match value {
            toml::Value::Table(_) => collect_credentials(value, key, stored, vars),
            toml::Value::Array(items) if names_a_variable => {
                vars.extend(items.iter().filter_map(|i| i.as_str()).map(str::to_owned));
            }
            toml::Value::Array(items) => {
                for item in items {
                    collect_credentials(item, key, stored, vars);
                }
            }
            toml::Value::String(text) if names_a_variable => vars.push(text.clone()),
            toml::Value::String(text) if holds_a_credential => stored.push(text.clone()),
            _ => {}
        }
    }
}

/// Whether a submitted prompt is a `/provider` line that may hold a key, so that no recall list keeps it (R-221 (2)).
/// An unset variable in the usual capitals is an ordinary mistake, not a key.
pub(crate) fn may_hold_a_key(prompt: &str) -> bool {
    let Some((_, args)) = prompt.split_once("/provider") else {
        return false;
    };
    let words: Vec<&str> = args.split_whitespace().collect();
    SecretDetector::load().hits_any(args)
        || match words.as_slice() {
            [_, url, rest @ ..] if url.contains("://") => {
                bare_address(url).is_err()
                    || rest.iter().any(|word| {
                        !names_a_set_variable(word, &process_env)
                            && !word
                                .chars()
                                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    })
            }
            _ => false,
        }
}

/// `word` is the name of an environment variable that is set now.
fn names_a_set_variable(word: &str, env: &impl Fn(&str) -> Option<String>) -> bool {
    word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && set_in(env, word)
}

/// A typed base URL that is an address and nothing else: no user, password, query or fragment, where a key may sit.
fn bare_address(base_url: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(base_url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        .ok_or("That is not an http:// or https:// base URL.")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "A base URL is the address only. Put a key in an environment variable and name it: \
             /provider <provider> <base-url> ENV_VAR"
                .into(),
        );
    }
    Ok(url)
}

/// A line for an address that sends the key over the network unencrypted; empty for any other.
fn plaintext_warning(base_url: &str) -> &'static str {
    let remote_http = url::Url::parse(base_url).is_ok_and(|u| {
        u.scheme() == "http"
            && match u.host() {
                Some(url::Host::Domain(name)) => name != "localhost",
                Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
                None => false,
            }
    });
    if remote_http {
        "Warning: this address is http://, so the key and your prompts are not encrypted on the way.\n"
    } else {
        ""
    }
}

/// `/provider <id> <base-url> [ENV_VAR]`. A rejected argument is never repeated in the message: it may be a pasted key.
fn plan_endpoint(
    id: &str,
    base_url: &str,
    env_key: Option<&str>,
    entry: Option<&ModelProviderConfig>,
    built_in: Option<&Provider>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<ProviderOp, String> {
    let url = bare_address(base_url)?;
    if entry.is_none()
        && (id.is_empty()
            || id.len() > 64
            || id.starts_with('.')
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err("A new provider's name is up to 64 letters, digits, '-', '_' or '.'.".into());
    }
    let name = match env_key {
        Some(name) => {
            if !names_a_set_variable(name, env) {
                return Err(
                    "ENV_VAR must be the NAME of an environment variable that is set now, not the \
                     key itself. Nothing was written."
                        .into(),
                );
            }
            name.to_owned()
        }
        // An existing entry keeps its own credential, so this name is not used.
        None if entry.is_some() => default_env_var(id),
        None => match built_in {
            Some(provider) => {
                let name = env_var_for(provider, env).ok_or_else(|| no_key_message(provider))?;
                // The vendor's key goes to another address only when the user names it for that address.
                if url::Url::parse(provider.base_url).map(|u| u.origin()) != Ok(url.origin()) {
                    return Err(format!(
                        "Nothing was written. That is not {}'s own address. To send the key in {name} \
                         there: /provider {id} <base-url> {name}",
                        provider.label
                    ));
                }
                name.to_owned()
            }
            None => {
                let name = default_env_var(id);
                if key_discovery::PROVIDERS
                    .iter()
                    .any(|p| p.env_vars.contains(&name.as_str()))
                {
                    return Err(format!(
                        "To send the key in {name} to this address, name it explicitly: \
                         /provider {id} <base-url> {name}. Nothing was written."
                    ));
                }
                if !set_in(env, &name) {
                    return Err(format!(
                        "Set {name} to the key for this address, or name another variable: \
                         /provider {id} <base-url> ENV_VAR. A server that needs no key accepts \
                         any value. Nothing was written."
                    ));
                }
                name
            }
        },
    };
    let base_url = base_url.trim_end_matches('/').to_owned();
    let preset = match built_in {
        Some(provider) => Preset {
            base_url,
            ..Preset::of(provider, &name)
        },
        None => Preset::openai_compatible(base_url, Some(name)),
    };
    Ok(ProviderOp::Endpoint {
        preset,
        env_key_typed: env_key.is_some(),
    })
}

/// `<ID>_API_KEY`: the variable a provider Fuigo does not know reads its key from unless the user names one.
fn default_env_var(id: &str) -> String {
    let stem: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let digit_first = stem.starts_with(|c: char| c.is_ascii_digit());
    format!("{}{stem}_API_KEY", if digit_first { "_" } else { "" })
}

/// A typed value, else the first of `vars` that is set. `ok` guards what becomes part of a host name or path.
fn typed_or_env(
    typed: Option<&&str>,
    vars: &[&str],
    env: &impl Fn(&str) -> Option<String>,
    ok: impl Fn(char) -> bool,
) -> Option<String> {
    typed
        .map(|v| (*v).to_owned())
        .or_else(|| {
            vars.iter()
                .find_map(|v| env(v).filter(|v| !v.trim().is_empty()))
        })
        .map(|v| v.trim().to_owned())
        .filter(|v| v.len() <= 100 && !v.contains("..") && v.chars().all(ok))
}

fn region_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
}

/// `/provider vertex <model-id> [<project> <location>]`: Vertex AI's OpenAI-compatible endpoint, with `gcloud` tokens.
fn plan_vertex(rest: &[&str], env: &impl Fn(&str) -> Option<String>) -> Result<ProviderOp, String> {
    let usage = "Usage: /provider vertex <model-id> <project> <location>\n\
         Example: /provider vertex google/<gemini-model> my-project us-central1 (or global).\n\
         Project and location may come from GOOGLE_CLOUD_PROJECT or CLOUDSDK_CORE_PROJECT, and \
         GOOGLE_CLOUD_LOCATION or CLOUDSDK_COMPUTE_REGION. Sign in with `gcloud auth login` first.";
    if !matches!(rest.len(), 1 | 3) {
        return Err(usage.into());
    }
    let project = typed_or_env(
        rest.get(1),
        &["GOOGLE_CLOUD_PROJECT", "CLOUDSDK_CORE_PROJECT"],
        env,
        |c| region_char(c) || matches!(c, '.' | ':'),
    );
    let location = typed_or_env(
        rest.get(2),
        &["GOOGLE_CLOUD_LOCATION", "CLOUDSDK_COMPUTE_REGION"],
        env,
        region_char,
    );
    let (Some(project), Some(location)) = (project, location) else {
        return Err(usage.into());
    };
    // The `global` location is served by the host with no location prefix.
    let host = if location == "global" {
        "aiplatform.googleapis.com".to_owned()
    } else {
        format!("{location}-aiplatform.googleapis.com")
    };
    Ok(ProviderOp::Preset {
        preset: Preset::openai_compatible(
            format!("https://{host}/v1/projects/{project}/locations/{location}/endpoints/openapi"),
            None,
        ),
        model_id: rest[0].to_owned(),
    })
}

/// `/provider bedrock <model-id> [region]`: Amazon Bedrock's OpenAI-compatible endpoint, with a Bedrock API key.
fn plan_bedrock(
    rest: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Result<ProviderOp, String> {
    let usage = format!(
        "Usage: /provider bedrock <model-id> <region>\n\
         Example: /provider bedrock openai.gpt-oss-120b-1:0 us-west-2.\n\
         The region may come from AWS_REGION or AWS_DEFAULT_REGION; the key is a Bedrock API key \
         in {BEDROCK_KEY_VAR}."
    );
    if !matches!(rest.len(), 1 | 2) {
        return Err(usage);
    }
    let region = typed_or_env(
        rest.get(1),
        &["AWS_REGION", "AWS_DEFAULT_REGION"],
        env,
        region_char,
    )
    .ok_or(usage)?;
    if !set_in(env, BEDROCK_KEY_VAR) {
        return Err(format!(
            "No key found for Amazon Bedrock. Set {BEDROCK_KEY_VAR} to a Bedrock API key and run \
             this again. Nothing was written."
        ));
    }
    Ok(ProviderOp::Preset {
        preset: Preset::openai_compatible(
            format!("https://bedrock-runtime.{region}.amazonaws.com/openai/v1"),
            Some(BEDROCK_KEY_VAR.to_owned()),
        ),
        model_id: rest[0].to_owned(),
    })
}

/// The name is not repeated: it may be a key typed in the wrong place.
fn unknown_provider() -> String {
    let known: Vec<&str> = key_discovery::PROVIDERS
        .iter()
        .map(|p| p.id)
        .chain(["gateway", "vertex", "bedrock"])
        .collect();
    format!(
        "Unknown provider. Known: {}\nTo add one: /provider <name> <base-url> [ENV_VAR]",
        known.join(", ")
    )
}

fn no_key_message(provider: &Provider) -> String {
    format!(
        "No key found for {}. Set {} and run this again — \
         the variable must exist now, because only its NAME is written to \
         config.toml and it is read at each startup.",
        provider.label,
        provider.env_vars.join(" or ")
    )
}

/// FluxRouter is the configured endpoint, not a third party. Its key belongs
/// in the single-credential path (`auth.json` / `FUIGO_API_KEY`), which is
/// what the first-run key prompt uses. Writing it as a `model_provider`
/// instead would produce a second, divergent place the same credential is
/// configured.
fn configured_endpoint_message(provider: &Provider) -> String {
    format!(
        "{} is the configured endpoint, not a third-party provider. \
         Set {} in your environment, or use the API-key prompt.",
        provider.label,
        provider
            .env_vars
            .first()
            .copied()
            .unwrap_or("FUIGO_API_KEY")
    )
}

/// Whether a built-in provider's entry runs on the vendor's own variable, or names no credential at all.
fn uses_standard_key(entry: &ModelProviderConfig, provider: &Provider) -> bool {
    entry.auth.is_none()
        && entry.auth_provider.is_none()
        && entry.api_key.is_none()
        && entry.env_key.as_ref().is_none_or(|keys| {
            keys.names()
                .iter()
                .all(|name| provider.env_vars.contains(name))
        })
}

/// What an entry says, for the user: its address, the NAME of its credential, its models and how to change it.
fn describe_entry(id: &str, config: &Config) -> String {
    let Some(entry) = config.model_providers.get(id) else {
        return format!("[model_providers.{id}] is not in config.toml yet.\n");
    };
    let base_url = entry.base_url.as_deref().unwrap_or_default();
    // The order requests resolve a credential in: the static key, the variable, then a command.
    let credential = if entry.api_key.is_some() {
        "the api_key in config.toml".to_owned()
    } else if let Some(keys) = &entry.env_key {
        format!("${}", keys.names().join(" or $"))
    } else if entry.auth.is_some() || entry.auth_provider.is_some() {
        "a token from its auth command".to_owned()
    } else {
        "none".to_owned()
    };
    let models: Vec<&str> = config
        .config_models
        .iter()
        .filter(|(_, m)| m.model_provider.as_deref() == Some(id))
        .map(|(key, _)| key.as_str())
        .collect();
    let mut out = format!(
        "[model_providers.{id}]\n  base_url: {}\n  credential: {credential}\n  models: {}\n\
         Change it: /provider {id} <model-id>, or /provider {id} <base-url> [ENV_VAR]\n",
        if base_url.is_empty() {
            "not set".to_owned()
        } else {
            fuigo_auth::redact_url(base_url)
        },
        if models.is_empty() {
            "none bound yet".to_owned()
        } else {
            models.join(", ")
        },
    );
    out.push_str(plaintext_warning(base_url));
    out.push_str(&egress_warning(base_url));
    out
}

/// Ask `id` for its own model list now and render it, and have the agent list it too.
///
/// R-104 (2), R-122 (4): a command-auth provider's models enter `/model` only after its helper has run, and the agent
/// runs one only for a forced refresh. For such a provider the agent alone asks, so that the helper runs once.
pub(crate) async fn offer_models(id: &str, tx: &fuigo_acp_lib::AcpAgentTx) -> String {
    let config = match configured() {
        Ok((config, _)) => config,
        Err(message) => return message,
    };
    let Some(home) = fuigo_dirs::resolve_fuigo_home() else {
        return "No Fuigo home folder, so no model list was asked for.".to_owned();
    };
    let entry = config.model_providers.get(id);
    if entry.is_none() && !key_discovery::PROVIDERS.iter().any(|p| p.id == id) {
        return unknown_provider();
    }
    // R-221 (7): the request would carry the key unencrypted before the user has read the warning.
    let address = entry.and_then(|e| e.base_url.as_deref());
    if address.is_some_and(|url| !plaintext_warning(url).is_empty()) {
        return format!(
            "No model list was asked for, because the address is http://. \
             Name the model yourself: /provider {id} <model-id>"
        );
    }
    let by_command = entry.is_some_and(|e| {
        (e.auth.is_some() || e.auth_provider.is_some())
            && !e
                .env_key
                .as_ref()
                .is_some_and(|keys| keys.names().iter().any(|name| set_in(&process_env, name)))
    });
    let (tx, request) = (tx.clone(), force_refresh_request(id));
    let refresh = async move {
        if let Err(error) = fuigo_acp_lib::acp_send(request, &tx).await {
            tracing::warn!(?error, "model list refresh after /provider failed");
        }
    };
    if !by_command {
        let offer = list_models(&home, id, &config, process_env).await;
        // Its answer arrives as the usual models update, so nothing waits for it.
        tokio::spawn(refresh);
        return offer;
    }
    refresh.await;
    let ids = key_models::cached_model_ids(&home, id);
    if ids.is_empty() {
        return format!(
            "No model list from {id}: its auth command gave no token, or the address gave no list. \
             If you added {id} since Fuigo started, restart Fuigo first. \
             Name the model yourself: /provider {id} <model-id>"
        );
    }
    render_models(id, &ids)
}

/// The models a provider listed, the first of them by name, and how to take one.
fn render_models(id: &str, ids: &[String]) -> String {
    const SHOWN: usize = 40;
    let shown = ids
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut out = format!("Models {id} offers:\n  {}\n", shown.join("\n  "));
    if ids.len() > SHOWN {
        out.push_str(&format!("  ... and {} more\n", ids.len() - SHOWN));
    }
    out.push_str(&format!("Pick one: /provider {id} <model-id>\n"));
    out
}

/// Names the provider, so the agent runs that provider's credential helper and no other (R-221 (3)).
fn force_refresh_request(id: &str) -> acp::ExtRequest {
    let params = serde_json::json!({ "refresh": "force", "provider": id });
    acp::ExtRequest::new(
        "fuigo/models/list",
        serde_json::value::to_raw_value(&params)
            .unwrap_or_default()
            .into(),
    )
}

/// The model list of provider `id`, fetched now (W-CLI-34, W-CLI-35), or why there is none.
async fn list_models(
    home: &Path,
    id: &str,
    config: &Config,
    env: impl Fn(&str) -> Option<String>,
) -> String {
    let name_it = format!("Name the model yourself: /provider {id} <model-id>\n");
    if key_models::model_refresh_disabled(
        std::env::var_os("FUIGO_DISABLE_MODEL_REFRESH").as_deref(),
    ) {
        return format!(
            "FUIGO_DISABLE_MODEL_REFRESH is set, so no model list was asked for. {name_it}"
        );
    }
    let keyed = key_models::refresh(home, &env, Some(id), true, |p, var| {
        key_models::base_url_for(p, var, &config.model_providers)
    })
    .await
    .pop()
    .map(|listed| listed.result);
    let result = match keyed {
        Some(result) => Some(result),
        None => key_models::refresh_config_providers(
            home,
            &config.model_providers,
            &config.auth_providers,
            &env,
            Some(id),
            true,
        )
        .await
        .pop()
        .map(|(_, result)| result),
    };
    let why = match result {
        Some(Ok(_)) => return render_models(id, &key_models::cached_model_ids(home, id)),
        None => "no credential for it was found (the variable is not set, or the auth command gave no token)".to_owned(),
        Some(Err(FetchError::Blocked)) => "Fuigo's egress guard does not allow that address".to_owned(),
        Some(Err(FetchError::Transport)) => "it could not be reached".to_owned(),
        Some(Err(FetchError::Status(code))) => format!("it answered HTTP {code}"),
        Some(Err(FetchError::BadBody)) => "its answer was not a model list".to_owned(),
    };
    format!("No model list from {id}: {why}. {name_it}")
}

/// The write waits for `config.toml.lock`, so it runs as an effect off the
/// input thread (P49); its result is reported where the command was typed.
fn request_write(id: &str, op: ProviderOp) -> CommandResult {
    CommandResult::Action(crate::app::actions::Action::WriteProviderConfig(
        ProviderWriteRequest {
            id: id.to_owned(),
            op,
            // Resolved now, not when the queued write runs: a relative
            // `FUIGO_HOME` must not follow a later `/cd`.
            config_path: absolute_config_path(user_config_path()),
        },
    ))
}

/// A resolved `/provider` command: everything [`plan`] checked, ready to run.
/// Built on the input thread, run by `Effect::WriteProviderConfig` on the
/// blocking pool.
#[derive(Debug, Clone)]
pub struct ProviderWriteRequest {
    pub(crate) id: String,
    pub(crate) op: ProviderOp,
    /// The `config.toml` to write, made absolute when the command was accepted.
    pub(crate) config_path: PathBuf,
}

/// `path` made absolute against the current directory now (unchanged if that fails).
pub(crate) fn absolute_config_path(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

impl ProviderWriteRequest {
    /// The provider whose model list follows in a second message (R-221 (5)): the user has not named a model yet.
    pub(crate) fn offers_models(&self) -> Option<String> {
        matches!(self.op, ProviderOp::Show | ProviderOp::Endpoint { .. }).then(|| self.id.clone())
    }

    /// Do what was asked and render what the user sees: `Ok` for a message, `Err` for an error. Blocking.
    pub(crate) fn run(&self) -> Result<String, String> {
        let (id, path) = (self.id.as_str(), self.config_path.as_path());
        let written = match &self.op {
            ProviderOp::Show => {
                return Ok(format!(
                    "{}Asking {id} for its models...",
                    describe_entry(id, &configured()?.0)
                ));
            }
            ProviderOp::Preset { preset, model_id } => {
                write_provider_at(path, &preset.write(id, &[model_id]))
            }
            ProviderOp::Bind { model_id } => bind_model_at(path, id, model_id),
            ProviderOp::Endpoint {
                preset,
                env_key_typed,
            } => set_endpoint_at(path, &preset.write(id, &[]), *env_key_typed),
        };
        let outcome = written.map_err(|e| format!("Could not write config.toml: {e}"))?;
        let rendered = match &self.op {
            ProviderOp::Preset { preset, model_id } => {
                render_outcome(id, preset, model_id, path, outcome)
            }
            ProviderOp::Bind { model_id }
                if matches!(outcome, ProviderWriteOutcome::Written { .. }) =>
            {
                CommandResult::Message(format!(
                    "Bound {model_id} to [model_providers.{id}].\n\
                     Restart fuigo, then `/model {model_id}`."
                ))
            }
            _ if matches!(outcome, ProviderWriteOutcome::Written { .. }) => {
                CommandResult::Message(format!(
                    "Wrote the new address. Requests to it carry the credential named here.\n{}\
                     Restart fuigo to use it.\nAsking {id} for its models...",
                    describe_entry(id, &configured()?.0)
                ))
            }
            _ => CommandResult::Error(unparseable_message(path)),
        };
        match rendered {
            CommandResult::Message(m) => Ok(m),
            CommandResult::Error(e) => Err(e),
            other => Err(format!("unexpected /provider result: {other:?}")),
        }
    }
}

fn unparseable_message(config_path: &Path) -> String {
    format!(
        "Nothing was written. {} is not valid TOML, and Fuigo will not \
         overwrite a config it cannot parse.\n\
         Fix the syntax there, or move the file aside, then run \
         the same `/provider` command again.",
        config_path.display()
    )
}

/// The config file `/provider` writes, for naming in messages.
fn user_config_path() -> PathBuf {
    fuigo_tools::util::fuigo_home::fuigo_home().join(fuigo_config::USER_CONFIG_FILENAME)
}

/// Turn a write outcome into what the user sees.
///
/// Split out from [`ProviderWriteRequest::run`] so both branches can be exercised without a real
/// `~/.fuigo`. A skipped write is an error, not a message: the previous code
/// printed the success text for a call that wrote no bytes, so the user
/// restarted into an unchanged config with only a `tracing::warn!` to explain it.
fn render_outcome(
    id: &str,
    preset: &Preset,
    model_id: &str,
    config_path: &Path,
    outcome: ProviderWriteOutcome,
) -> CommandResult {
    let kept = match outcome {
        ProviderWriteOutcome::SkippedUnparseableConfig => {
            return CommandResult::Error(unparseable_message(config_path));
        }
        ProviderWriteOutcome::PartialProviderPair {
            present,
            present_value,
            missing,
        } => {
            return CommandResult::Error(format!(
                "Nothing was written. [model_providers.{id}] has a custom \
                 {present} ({present_value:?}) but no {missing}.\n\
                 An endpoint and the credential for it are one setting: with \
                 only one of them, Fuigo would fill the other in from its own \
                 defaults and send that credential somewhere you did not \
                 choose.\n\
                 Set both {present} and {missing} in {}, or remove {present} \
                 and run `/provider {id} {model_id}` again to take Fuigo's pair.",
                config_path.display()
            ));
        }
        ProviderWriteOutcome::Written { kept } => kept,
    };

    // What the provider table now says, which is the requested value except
    // where an existing setting was kept. `kept` holds both halves of the
    // base_url/env_key pair or neither — `write_provider_at` refuses a half-set
    // pair — so these two are always the pair actually in force together.
    let kept_value = |key: &str| {
        kept.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, existing)| existing.as_str())
    };
    let effective_base_url = kept_value("base_url").unwrap_or(&preset.base_url);

    let mut out = format!(
        "Wrote [model_providers.{id}] and bound {model_id} to it.\n\
         Provider base_url: {effective_base_url}\n"
    );
    match kept_value("env_key").or(preset.env_key.as_deref()) {
        Some(name) => out.push_str(&format!(
            "Provider env_key: ${name}. Other configured credentials may take precedence.\n"
        )),
        None => out.push_str(&format!(
            "Provider auth: `{GCLOUD} {}`, run when a token is needed.\n",
            GCLOUD_ARGS.join(" ")
        )),
    }
    for (key, existing) in &kept {
        out.push_str(&format!(
            "Left [model_providers.{id}].{key} as you had it ({existing:?}); \
             it was not overwritten.\n"
        ));
    }
    out.push_str(&egress_warning(effective_base_url));
    if id == "bedrock" && model_id.contains("anthropic.") {
        out.push_str(
            "Warning: AWS does not serve Claude models on this OpenAI-compatible endpoint, so \
             requests for this model will fail. OpenAI gpt-oss and other models that support \
             Chat Completions work.\n",
        );
    }
    out.push_str(&format!("Restart fuigo, then `/model {model_id}`."));
    CommandResult::Message(out)
}

/// A line for an address the egress guard will not let requests reach; empty for any other.
fn egress_warning(base_url: &str) -> String {
    let Some(host) = blocked_upstream_host(base_url) else {
        return String::new();
    };
    format!(
        "Warning: Fuigo's egress guard refuses to resolve {host}, so requests \
         to this provider will fail with a resolver error. Set \
         {ENV_ALLOW_UPSTREAM_HOSTS}=1 in the environment to lift the block; \
         it lifts it for every connection this Fuigo process makes, \
         telemetry hosts included.\n"
    )
}

/// The escape hatch `fuigo-extra-ca/src/egress.rs` reads
/// (`egress::ENV_FUIGO_ALLOW_UPSTREAM_HOSTS`).
/// The guard's own escape-hatch variable. An alias, not a copy: it resolves to
/// the same constant `fuigo-extra-ca` reads, so the message cannot name a
/// variable the guard does not honour.
const ENV_ALLOW_UPSTREAM_HOSTS: &str = fuigo_extra_ca::egress::ENV_FUIGO_ALLOW_UPSTREAM_HOSTS;

/// The host of `base_url` when the egress guard is active and would refuse to
/// resolve it; `None` when the request would be allowed to leave.
///
/// Calls the guard's own predicates rather than copying its domain list, so
/// this cannot answer differently from the resolver that will actually refuse
/// the connection.
fn blocked_upstream_host(base_url: &str) -> Option<String> {
    let host = url::Url::parse(base_url).ok()?.host_str()?.to_owned();
    fuigo_extra_ca::egress::is_refused_host(&host).then_some(host)
}

/// The provider's first environment variable that is actually set here.
///
/// A `&'static str` from the provider's own list, so the name written to config
/// is one Fuigo knows how to read back — never user-supplied text.
fn env_var_for(provider: &Provider, env: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let discovered = key_discovery::discover_with(env);
    let found = discovered.iter().find(|d| d.provider.id == provider.id)?;
    provider
        .env_vars
        .iter()
        .copied()
        .find(|name| *name == found.env_var)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::model_state::ModelState;
    use crate::app::bundle::BundleState;

    /// `run` never reads this context for `/provider`; the paths under test are
    /// argument parsing and provider lookup, both of which return before any
    /// app state or file is touched.
    fn run(args: &str) -> CommandResult {
        let models = ModelState::default();
        let bundle = BundleState::default();
        let mut ctx = CommandExecCtx {
            models: &models,
            session_id: None,
            bundle_state: &bundle,
            screen_mode: crate::app::ScreenMode::Inline,
            billing_surface_visible: true,
            usage_command_visible: true,
            pager_state: crate::settings::PagerLocalSnapshot::default(),
        };
        ProviderCommand.run(&mut ctx, args)
    }

    fn message(result: CommandResult) -> String {
        match result {
            CommandResult::Message(m) | CommandResult::Error(m) => m,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn bare_invocation_lists_every_known_provider() {
        let out = message(run(""));
        for provider in key_discovery::PROVIDERS {
            assert!(
                out.contains(provider.id),
                "{} missing from:\n{out}",
                provider.id
            );
        }
    }

    /// The listing renders key presence, never key material.
    #[test]
    fn the_listing_names_env_vars_not_values() {
        let out = message(run(""));
        for provider in key_discovery::PROVIDERS {
            for var in provider.env_vars {
                // Either "set VAR1 or VAR2" or "VAR = masked".
                assert!(
                    out.contains(var) || out.contains(provider.id),
                    "{var} missing from:\n{out}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_provider_is_refused_and_lists_the_known_ones() {
        let out = message(run("nope some-model"));
        assert!(out.contains("Unknown provider"), "{out}");
        assert!(out.contains("anthropic"), "{out}");
    }

    /// The id is judged before the model argument is missed. Reporting
    /// `Usage: /provider nonsense <model-id>` would tell the user to supply a
    /// model for a provider that does not exist.
    #[test]
    fn an_unknown_provider_with_no_model_is_reported_as_unknown_not_as_usage() {
        let out = message(run("nonsense"));
        assert!(out.contains("Unknown provider"), "{out}");
        assert!(
            out.contains("anthropic"),
            "the known ids must be listed: {out}"
        );
        assert!(
            !out.contains("Usage:"),
            "must not imply the id is valid and only the model is missing: {out}"
        );
    }

    #[test]
    fn extra_arguments_are_refused_rather_than_ignored() {
        let out = message(run("anthropic model-a model-b"));
        assert!(out.contains("Usage:"), "{out}");
    }

    /// The configured endpoint is not a `model_provider`; routing its key that
    /// way would configure the same credential in two divergent places.
    #[test]
    fn the_configured_endpoint_is_refused() {
        let out = message(run("fluxrouter some-model"));
        assert!(out.contains("configured endpoint"), "{out}");
    }

    /// Every provider this command can write must carry protocol metadata. A
    /// `base_url` alone does not say how to talk to a host, and the Anthropic
    /// entry is the proof: it is neither Chat Completions nor Bearer.
    #[test]
    fn every_provider_declares_its_protocol_and_auth() {
        for provider in key_discovery::PROVIDERS {
            assert!(
                matches!(
                    provider.api_backend,
                    "chat_completions" | "responses" | "messages"
                ),
                "{} has an api_backend TOML spelling the shell cannot parse: {:?}",
                provider.id,
                provider.api_backend
            );
            assert!(
                matches!(provider.auth_scheme, "bearer" | "x_api_key"),
                "{} has an auth_scheme TOML spelling the shell cannot parse: {:?}",
                provider.id,
                provider.auth_scheme
            );
        }
        let anthropic = key_discovery::PROVIDERS
            .iter()
            .find(|p| p.id == "anthropic")
            .expect("anthropic is a known provider");
        assert_eq!(anthropic.api_backend, "messages");
        assert_eq!(anthropic.auth_scheme, "x_api_key");
        assert!(
            anthropic
                .extra_headers
                .iter()
                .any(|(name, _)| *name == "anthropic-version"),
            "the Messages API requires an anthropic-version header"
        );
    }

    // ---- subscriptions are providers: listed with their state, bound with no TOML ----

    use fuigo_shell::auth::provider_status::FluxState;
    use fuigo_shell::auth::subscription::catalog::SignedIn;

    fn status_with_xai(models: &[&str]) -> ProviderStatus {
        ProviderStatus {
            flux: FluxState::NotSet,
            subscriptions: vec![SignedIn {
                provider: SubscriptionProvider::Xai,
                accounts: vec!["acct-42".into()],
                model_ids: models.iter().map(|m| (*m).to_string()).collect(),
            }],
            env_keys: vec![],
            sso_configured: false,
            flux_operated: false,
            flux_browser_signin: false,
        }
    }

    fn model_state_with(ids: &[&str]) -> ModelState {
        let mut models = ModelState::default();
        for id in ids {
            models.available.insert(
                acp::ModelId::new(*id),
                acp::ModelInfo::new(acp::ModelId::new(*id), (*id).to_string()),
            );
        }
        models
    }

    fn bind(
        status: &ProviderStatus,
        models: &ModelState,
        sub: SubscriptionProvider,
        model: Option<&str>,
    ) -> CommandResult {
        let bundle = BundleState::default();
        let ctx = CommandExecCtx {
            models,
            session_id: None,
            bundle_state: &bundle,
            screen_mode: crate::app::ScreenMode::Inline,
            billing_surface_visible: true,
            usage_command_visible: true,
            pager_state: crate::settings::PagerLocalSnapshot::default(),
        };
        bind_subscription_model(&ctx, status, sub, model)
    }

    #[test]
    fn a_signed_in_subscription_with_no_model_lists_the_accounts_models() {
        let out = message(bind(
            &status_with_xai(&["grok-4.7", "grok-3"]),
            &ModelState::default(),
            SubscriptionProvider::Xai,
            None,
        ));
        assert!(
            out.contains("Grok subscription") && !out.contains("acct-42"),
            "{out}"
        );
        assert!(
            out.find("grok-4.7").unwrap() < out.find("grok-3").unwrap(),
            "best first: {out}"
        );
        assert!(
            out.contains("/provider grok-subscription <model-id>"),
            "{out}"
        );
    }

    #[test]
    fn a_subscription_that_is_not_signed_in_says_how_to_fix_it() {
        let out = message(bind(
            &status_with_xai(&["grok-4.7"]),
            &ModelState::default(),
            SubscriptionProvider::Chatgpt,
            None,
        ));
        assert_eq!(out, "ChatGPT subscription: not signed in: /login");
    }

    /// Binding needs no TOML: the signed-in account's model is switched to and saved as the default.
    #[test]
    fn binding_a_signed_in_model_switches_to_it_with_no_config_file() {
        let models = model_state_with(&["xai/grok-4.7"]);
        let result = bind(
            &status_with_xai(&["grok-4.7"]),
            &models,
            SubscriptionProvider::Xai,
            Some("grok-4.7"),
        );
        match result {
            CommandResult::Action(crate::app::actions::Action::SetDefaultModel(id)) => {
                assert_eq!(id.0.as_ref(), "xai/grok-4.7");
            }
            other => panic!("expected SetDefaultModel, got {other:?}"),
        }
    }

    #[test]
    fn a_model_the_account_never_listed_is_refused_not_invented() {
        let models = model_state_with(&["xai/grok-4.7"]);
        let out = message(bind(
            &status_with_xai(&["grok-4.7"]),
            &models,
            SubscriptionProvider::Xai,
            Some("grok-99"),
        ));
        assert!(
            out.contains("not in the Grok subscription model list"),
            "{out}"
        );
    }

    #[test]
    fn a_listed_model_missing_from_this_sessions_catalog_asks_for_a_restart() {
        let out = message(bind(
            &status_with_xai(&["grok-4.7"]),
            &ModelState::default(),
            SubscriptionProvider::Xai,
            Some("grok-4.7"),
        ));
        assert!(out.contains("Restart Fuigo"), "{out}");
    }

    #[test]
    fn the_subscription_names_are_accepted_by_the_command_before_the_key_table() {
        let out = message(run("grok-subscription"));
        assert!(
            out.contains("Grok subscription"),
            "the subscription slug must not fall through to the unknown-provider error: {out}"
        );
        assert!(!out.contains("Unknown provider"), "{out}");
    }

    #[test]
    fn the_listing_shows_both_subscriptions_with_their_state() {
        let out = message(run(""));
        assert!(
            out.contains("chatgpt-subscription") && out.contains("grok-subscription"),
            "{out}"
        );
        assert!(out.contains("fluxrouter"), "{out}");
        assert!(out.contains("Recommended"), "{out}");
    }

    fn provider_named(id: &str) -> &'static Provider {
        key_discovery::PROVIDERS
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("{id} is a known provider"))
    }

    fn render(id: &str, outcome: ProviderWriteOutcome) -> CommandResult {
        render_outcome(
            id,
            &Preset::of(provider_named(id), "ANTHROPIC_API_KEY"),
            "some-model",
            Path::new("/home/u/.fuigo/config.toml"),
            outcome,
        )
    }

    /// F4: a write that wrote nothing must not print the success text. The
    /// user would otherwise restart into an unchanged config.
    #[test]
    fn a_skipped_write_is_an_error_that_names_the_file_and_the_fix() {
        let result = render("anthropic", ProviderWriteOutcome::SkippedUnparseableConfig);
        assert!(
            matches!(result, CommandResult::Error(_)),
            "a skipped write must not be reported as success"
        );
        let out = message(result);
        assert!(out.contains("Nothing was written"), "{out}");
        assert!(out.contains("/home/u/.fuigo/config.toml"), "{out}");
        assert!(out.contains("not valid TOML"), "{out}");
        assert!(out.contains("move the file aside"), "{out}");
        assert!(
            !out.contains("Restart fuigo"),
            "must not tell the user to restart into an unchanged config: {out}"
        );
    }

    /// F4 (other branch): a real write still reports what it did.
    #[test]
    fn a_completed_write_reports_the_table_the_binding_and_the_credential() {
        let out = message(render(
            "anthropic",
            ProviderWriteOutcome::Written { kept: Vec::new() },
        ));
        assert!(out.contains("[model_providers.anthropic]"), "{out}");
        assert!(out.contains("some-model"), "{out}");
        assert!(out.contains("$ANTHROPIC_API_KEY"), "{out}");
        assert!(
            out.contains(provider_named("anthropic").base_url),
            "the endpoint half of the pair must be named too: {out}"
        );
        assert!(out.contains("Restart fuigo"), "{out}");
        assert!(!out.contains("Left ["), "nothing was kept: {out}");
    }

    #[test]
    fn success_describes_provider_settings_without_claiming_effective_auth() {
        let out = message(render(
            "anthropic",
            ProviderWriteOutcome::Written { kept: Vec::new() },
        ));
        assert!(out.contains("Provider env_key:"));
        assert!(!out.contains("Credential:"));
        assert!(!out.contains("the value is not in config.toml"));
    }

    /// A half-set provider pair is a refusal, not a success with a footnote.
    /// The message must name the key that is present, the one that is missing,
    /// and both ways out.
    #[test]
    fn a_half_set_provider_pair_is_an_error_naming_the_problem_and_the_fix() {
        let result = render(
            "anthropic",
            ProviderWriteOutcome::PartialProviderPair {
                present: "env_key",
                present_value: "CORP_ANTHROPIC_KEY".to_owned(),
                missing: "base_url",
            },
        );
        assert!(
            matches!(result, CommandResult::Error(_)),
            "a refused write must not be reported as success"
        );
        let out = message(result);
        assert!(out.contains("Nothing was written"), "{out}");
        assert!(out.contains("[model_providers.anthropic]"), "{out}");
        assert!(out.contains("env_key"), "{out}");
        assert!(out.contains("CORP_ANTHROPIC_KEY"), "{out}");
        assert!(out.contains("no base_url"), "{out}");
        assert!(out.contains("/home/u/.fuigo/config.toml"), "{out}");
        assert!(
            !out.contains("Restart fuigo"),
            "must not tell the user to restart into an unchanged config: {out}"
        );
    }

    /// F5: when the editor kept a hand-written provider setting, say so plainly
    /// and name the value that is actually in force — reporting the vendor
    /// default the user did not get would be the same lie in a new place.
    #[test]
    fn a_kept_provider_setting_is_named_and_the_credential_line_follows_it() {
        let out = message(render(
            "anthropic",
            ProviderWriteOutcome::Written {
                kept: vec![
                    ("base_url", "https://claude-proxy.corp/v1".to_owned()),
                    ("env_key", "CORP_ANTHROPIC_KEY".to_owned()),
                ],
            },
        ));
        assert!(
            out.contains("Left [model_providers.anthropic].base_url"),
            "{out}"
        );
        assert!(out.contains("https://claude-proxy.corp/v1"), "{out}");
        assert!(
            out.contains("Left [model_providers.anthropic].env_key"),
            "{out}"
        );
        assert!(
            out.contains("$CORP_ANTHROPIC_KEY"),
            "the credential line must name the env var actually in the config: {out}"
        );
        assert!(!out.contains("$ANTHROPIC_API_KEY"), "{out}");
    }

    /// F6: `/provider xai <model>` writes a config the egress guard will not
    /// let out. The write succeeds, so the warning is the only thing standing
    /// between the user and an opaque resolver error at the first request.
    #[test]
    #[serial_test::serial(FUIGO_ALLOW_UPSTREAM_HOSTS)]
    fn warns_that_the_egress_guard_blocks_the_xai_host() {
        // Empty is not one of the truthy spellings, so the guard is on.
        let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "");

        let out = message(render(
            "xai",
            ProviderWriteOutcome::Written { kept: Vec::new() },
        ));
        assert!(out.contains("api.x.ai"), "{out}");
        assert!(out.contains("FUIGO_ALLOW_UPSTREAM_HOSTS=1"), "{out}");
        assert!(out.contains("egress guard"), "{out}");
        // P87: the hint says what the variable really unlocks (process-wide).
        assert!(
            out.contains("every connection this Fuigo process makes"),
            "{out}"
        );
    }

    /// F6 (negative, guard lifted): the config now works, so there is nothing
    /// to warn about.
    #[test]
    #[serial_test::serial(FUIGO_ALLOW_UPSTREAM_HOSTS)]
    fn does_not_warn_when_the_upstream_block_is_lifted() {
        let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "1");

        let out = message(render(
            "xai",
            ProviderWriteOutcome::Written { kept: Vec::new() },
        ));
        assert!(!out.contains("FUIGO_ALLOW_UPSTREAM_HOSTS=1"), "{out}");
    }

    /// P187: a host list that names the provider's host lifts the block for it,
    /// so there is nothing to warn about; a list that does not name it still warns.
    #[test]
    #[serial_test::serial(FUIGO_ALLOW_UPSTREAM_HOSTS)]
    fn does_not_warn_when_the_host_list_names_the_provider_host() {
        {
            let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "api.x.ai");
            let out = message(render(
                "xai",
                ProviderWriteOutcome::Written { kept: Vec::new() },
            ));
            assert!(!out.contains("egress guard"), "{out}");
        }
        let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "auth.x.ai");
        let out = message(render(
            "xai",
            ProviderWriteOutcome::Written { kept: Vec::new() },
        ));
        assert!(out.contains("egress guard"), "{out}");
    }

    /// F6 (negative, allowed host): a provider the guard never touches must not
    /// carry a warning, or the warning stops meaning anything.
    #[test]
    #[serial_test::serial(FUIGO_ALLOW_UPSTREAM_HOSTS)]
    fn does_not_warn_for_a_provider_the_guard_allows() {
        let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "");

        for id in ["anthropic", "openai", "groq"] {
            let out = message(render(
                id,
                ProviderWriteOutcome::Written { kept: Vec::new() },
            ));
            assert!(!out.contains("egress guard"), "{id}: {out}");
        }
    }

    /// F6 (kept base_url): the warning must follow the URL that is actually in
    /// the config. Someone who pointed `xai` at their own proxy is not blocked.
    ///
    /// `kept` carries BOTH halves, because that is the only shape
    /// `write_provider_at` can produce for a customised pair — a half-set pair
    /// is refused before any write.
    #[test]
    #[serial_test::serial(FUIGO_ALLOW_UPSTREAM_HOSTS)]
    fn judges_the_kept_base_url_not_the_vendor_default() {
        let _guard = crate::test_util::EnvVarGuard::set(ENV_ALLOW_UPSTREAM_HOSTS, "");

        let out = message(render(
            "xai",
            ProviderWriteOutcome::Written {
                kept: vec![
                    ("base_url", "https://grok-proxy.corp/v1".to_owned()),
                    ("env_key", "CORP_XAI_KEY".to_owned()),
                ],
            },
        ));
        assert!(!out.contains("egress guard"), "{out}");
        assert!(
            out.contains("https://grok-proxy.corp/v1") && out.contains("$CORP_XAI_KEY"),
            "the message must name the pair actually in force: {out}"
        );
    }

    /// Reserved in the shell so a skill cannot claim the spelling and become
    /// invocable by a model. The registry-wide version of this assertion lives
    /// in `slash::commands::tests`; this one names the reason.
    #[test]
    fn the_name_is_reserved_so_a_skill_cannot_shadow_it() {
        assert!(
            fuigo_shell::session::PAGER_COMMAND_KEYS.contains(&ProviderCommand.name()),
            "/provider must be reserved, or a skill could take the name"
        );
    }

    /// P49: `/provider` no longer writes on the input thread. It returns the
    /// resolved write as an action; nothing touches `config.toml` yet.
    #[test]
    fn a_valid_provider_command_returns_the_write_as_an_action() {
        let result = request_write("anthropic", anthropic_preset("claude-x"));
        let CommandResult::Action(crate::app::actions::Action::WriteProviderConfig(req)) = result
        else {
            panic!("expected a deferred write");
        };
        assert_eq!(req.id, "anthropic");
        assert!(matches!(&req.op, ProviderOp::Preset { model_id, .. } if model_id == "claude-x"));
        assert!(
            req.config_path.is_absolute(),
            "{}",
            req.config_path.display()
        );
        assert!(
            req.config_path
                .ends_with(fuigo_config::USER_CONFIG_FILENAME)
        );
    }

    /// The destination is fixed when the command is accepted: a relative
    /// `FUIGO_HOME` is resolved against the directory current THEN.
    #[test]
    fn a_relative_config_path_is_made_absolute_at_acceptance() {
        let p = absolute_config_path(PathBuf::from(".fuigo/config.toml"));
        assert!(p.is_absolute(), "{}", p.display());
        assert!(p.ends_with(".fuigo/config.toml"));
    }

    /// The deferred write, run, writes the binding and renders the message the
    /// synchronous command used to return.
    #[test]
    fn the_deferred_write_writes_and_renders_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let req = ProviderWriteRequest {
            id: "anthropic".into(),
            op: anthropic_preset("claude-x"),
            config_path: path.clone(),
        };
        let msg = req.run().expect("written");
        assert!(
            msg.starts_with("Wrote [model_providers.anthropic]"),
            "{msg}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[model.claude-x]") || text.contains("claude-x"),
            "{text}"
        );

        std::fs::write(&path, "this is = = not toml").unwrap();
        let err = req.run().expect_err("unparseable config");
        assert!(err.contains("Nothing was written"), "{err}");
    }

    // ---- W-CLI-32 to W-CLI-35: edit an entry, a vendor's own model list, gateways, Vertex AI, Bedrock ----

    fn anthropic_preset(model: &str) -> ProviderOp {
        ProviderOp::Preset {
            preset: Preset::of(provider_named("anthropic"), "ANTHROPIC_API_KEY"),
            model_id: model.into(),
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn config_from(text: &str) -> Config {
        Config::new_from_toml_cfg(&toml::from_str(text).unwrap()).unwrap()
    }

    /// Plan `/provider <args>` against the config at `path` and run it, as the command and its effect do.
    fn run_planned(path: &Path, args: &str, vars: &[(&str, &str)]) -> Result<String, String> {
        let parts: Vec<&str> = args.split_whitespace().collect();
        let (config, _) = configured()?;
        ProviderWriteRequest {
            id: parts[0].into(),
            op: plan(parts[0], &parts[1..], &config.model_providers, env(vars))?,
            config_path: path.to_owned(),
        }
        .run()
    }

    fn table_at(path: &Path) -> toml::Table {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// A mock provider: answers `/v1/models` with `ids` and records each request's `authorization`.
    async fn models_server(
        ids: &[&str],
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let data: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id }))
            .collect();
        let body = serde_json::json!({ "data": data }).to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let record = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let auth = request
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("no authorization");
                record.lock().unwrap().push(auth.to_owned());
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (base, seen)
    }

    #[test]
    fn provider_edit_existing_entry() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::provider_edit_existing_entry",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        std::fs::write(
            &path,
            "[model_providers.corp]\nbase_url = \"https://old.example/v1\"\nenv_key = \"CORP_KEY\"\n\
             api_backend = \"responses\"\n",
        )
        .unwrap();

        // With no model: the entry as it is, and nothing is written.
        let before = std::fs::read(&path).unwrap();
        let shown = run_planned(&path, "corp", &[]).unwrap();
        assert!(
            shown.contains("https://old.example/v1") && shown.contains("$CORP_KEY"),
            "{shown}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A model: bound to the entry, which is not touched.
        run_planned(&path, "corp big-model", &[]).unwrap();
        let table = table_at(&path);
        assert_eq!(
            table["model"]["big-model"]["model_provider"].as_str(),
            Some("corp")
        );
        assert_eq!(
            table["model_providers"]["corp"]["base_url"].as_str(),
            Some("https://old.example/v1")
        );

        // An address on the same host: replaced, with the credential and the protocol the user had, both named.
        let out = run_planned(&path, "corp https://old.example/v2/", &[]).unwrap();
        assert!(
            out.contains("https://old.example/v2") && out.contains("$CORP_KEY"),
            "{out}"
        );
        let corp = table_at(&path)["model_providers"]["corp"].clone();
        assert_eq!(corp["base_url"].as_str(), Some("https://old.example/v2"));
        assert_eq!(corp["env_key"].as_str(), Some("CORP_KEY"));
        assert_eq!(corp["api_backend"].as_str(), Some("responses"));

        // An address and a variable: both replaced.
        run_planned(
            &path,
            "corp https://new.example/v1 OTHER_KEY",
            &[("OTHER_KEY", "v")],
        )
        .unwrap();
        assert_eq!(
            table_at(&path)["model_providers"]["corp"]["env_key"].as_str(),
            Some("OTHER_KEY")
        );
    }

    /// A typed pair must govern what is sent: an entry holding a credential that would win over the typed variable
    /// keeps its old secret away from the new address, and an `api_base_url` would make the typed address a fiction.
    #[test]
    fn an_endpoint_edit_the_entry_would_not_follow_is_refused_and_writes_nothing() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::an_endpoint_edit_the_entry_would_not_follow_is_refused_and_writes_nothing",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        for (extra, named) in [
            ("api_key = \"old-secret\"", "api_key"),
            ("auth = { command = \"old-secret\" }", "auth"),
            ("api_base_url = \"https://key.example/v1\"", "api_base_url"),
        ] {
            let text =
                format!("[model_providers.corp]\nbase_url = \"https://old.example/v1\"\n{extra}\n");
            std::fs::write(&path, &text).unwrap();
            let error = run_planned(
                &path,
                "corp https://new.example/v1 OTHER_KEY",
                &[("OTHER_KEY", "v")],
            )
            .unwrap_err();
            assert!(error.contains(named), "{error}");
            assert!(!error.contains("old-secret"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[tokio::test]
    #[serial_test::serial(FUIGO_DISABLE_MODEL_REFRESH)]
    async fn provider_offers_vendor_model_list() {
        let _refresh = crate::test_util::EnvVarGuard::set("FUIGO_DISABLE_MODEL_REFRESH", "");
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = models_server(&["alpha", "beta"]).await;
        let config = config_from(&format!(
            "[model_providers.corp]\nbase_url = \"{base}\"\nenv_key = \"CORP_KEY\"\n"
        ));
        let out = list_models(
            home.path(),
            "corp",
            &config,
            env(&[("CORP_KEY", "corp-secret")]),
        )
        .await;
        assert!(out.contains("alpha") && out.contains("beta"), "{out}");
        assert!(out.contains("/provider corp <model-id>"), "{out}");
        assert!(!out.contains("corp-secret"), "{out}");
        assert_eq!(*seen.lock().unwrap(), ["authorization: Bearer corp-secret"]);

        // No credential: nothing is asked and the answer says why.
        let out = list_models(home.path(), "corp", &config, env(&[])).await;
        assert!(out.contains("No model list from corp"), "{out}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// A vendor key must never reach another address: an `openai` entry on a proxy with its own variable is listed
    /// with that variable, though `OPENAI_API_KEY` is set too.
    #[tokio::test]
    #[serial_test::serial(FUIGO_DISABLE_MODEL_REFRESH)]
    async fn a_vendor_key_is_not_sent_to_an_entrys_own_address() {
        let _refresh = crate::test_util::EnvVarGuard::set("FUIGO_DISABLE_MODEL_REFRESH", "");
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = models_server(&["m"]).await;
        let vars = [
            ("OPENAI_API_KEY", "sk\x2dtest-openai-key-0123456789"),
            ("CORP_KEY", "corp-secret"),
        ];
        let config = config_from(&format!(
            "[model_providers.openai]\nbase_url = \"{base}\"\nenv_key = \"CORP_KEY\"\n"
        ));
        list_models(home.path(), "openai", &config, env(&vars)).await;
        assert_eq!(*seen.lock().unwrap(), ["authorization: Bearer corp-secret"]);

        let config = config_from(&format!(
            "[model_providers.openai]\nbase_url = \"{base}\"\n"
        ));
        let out = list_models(home.path(), "openai", &config, env(&vars)).await;
        assert!(out.contains("Models openai offers"), "{out}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "an address-only entry uses the standard key");
        assert!(seen[1] == format!("authorization: Bearer {}", vars[0].1));
    }

    #[test]
    fn gateway_writes_openai_compatible_provider() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::gateway_writes_openai_compatible_provider",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        let out = run_planned(
            &path,
            "gateway https://gw.example/v1 GW_KEY",
            &[("GW_KEY", "gw-secret")],
        )
        .unwrap();
        assert!(
            out.contains("$GW_KEY") && !out.contains("gw-secret"),
            "{out}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("gw-secret"), "{text}");
        let gateway = table_at(&path)["model_providers"]["gateway"].clone();
        assert_eq!(gateway["base_url"].as_str(), Some("https://gw.example/v1"));
        assert_eq!(gateway["env_key"].as_str(), Some("GW_KEY"));
        assert_eq!(gateway["api_backend"].as_str(), Some("chat_completions"));
        assert_eq!(gateway["auth_scheme"].as_str(), Some("bearer"));
    }

    /// A key typed where a variable name belongs, or inside the URL, is refused and never repeated.
    #[test]
    fn a_pasted_key_is_refused_and_not_echoed() {
        for args in [
            "https://gw.example/v1 sk\x2dpasted-0123456789",
            "https://gw.example/v1 gsk_pasted0123456789",
            "https://u:pasted0123456789@gw.example/v1",
            "https://gw.example/v1?key=pasted0123456789",
            "ftp://pasted0123456789",
        ] {
            let rest: Vec<&str> = args.split_whitespace().collect();
            let error = plan(
                "gateway",
                &rest,
                &Providers::new(),
                env(&[("GATEWAY_API_KEY", "v")]),
            )
            .expect_err(args);
            assert!(!error.contains("pasted"), "{error}");
        }
    }

    #[test]
    fn vertex_preset_writes_command_auth_in_user_config() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::vertex_preset_writes_command_auth_in_user_config",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        run_planned(
            &path,
            "vertex google/some-model",
            &[
                ("GOOGLE_CLOUD_PROJECT", "my-project"),
                ("CLOUDSDK_COMPUTE_REGION", "us-central1"),
            ],
        )
        .unwrap();
        let table = table_at(&path);
        let vertex = &table["model_providers"]["vertex"];
        assert_eq!(
            vertex["base_url"].as_str(),
            Some(
                "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/\
                 us-central1/endpoints/openapi"
            )
        );
        assert_eq!(vertex["auth"]["command"].as_str(), Some(GCLOUD));
        assert_eq!(
            vertex["auth"]["args"].as_array().unwrap().len(),
            GCLOUD_ARGS.len()
        );
        assert_eq!(vertex["auth"]["token_ttl_secs"].as_integer(), Some(3000));
        assert!(vertex.get("env_key").is_none());
        assert_eq!(
            table["model"]["google/some-model"]["model_provider"].as_str(),
            Some("vertex")
        );

        // A second model binds to the entry that is there.
        run_planned(&path, "vertex google/other", &[]).unwrap();
        assert_eq!(
            table_at(&path)["model"]["google/other"]["model_provider"].as_str(),
            Some("vertex")
        );
    }

    #[test]
    fn cloud_presets_build_the_documented_hosts_and_refuse_anything_else_in_them() {
        let base = |id: &str, args: &[&str]| match plan(
            id,
            args,
            &Providers::new(),
            env(&[(BEDROCK_KEY_VAR, "k")]),
        ) {
            Ok(ProviderOp::Preset { preset, .. }) => Ok((preset.base_url, preset.env_key)),
            Ok(other) => panic!("{other:?}"),
            Err(message) => Err(message),
        };
        assert_eq!(
            base("vertex", &["google/m", "p", "global"]).unwrap(),
            (
                "https://aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi"
                    .to_owned(),
                None
            )
        );
        assert_eq!(
            base("bedrock", &["openai.gpt-oss-120b-1:0", "us-west-2"]).unwrap(),
            (
                "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1".to_owned(),
                Some(BEDROCK_KEY_VAR.to_owned())
            )
        );
        // What lands in a host name cannot name another host.
        assert!(base("vertex", &["m", "p", "evil.example/"]).is_err());
        assert!(base("bedrock", &["m", "evil.example/"]).is_err());
        // Missing parts are asked for.
        assert!(base("vertex", &["m"]).unwrap_err().contains("<project>"));
        assert!(base("bedrock", &["m"]).unwrap_err().contains("<region>"));
    }

    /// The agent runs a command-auth helper only for a forced refresh, so this is what lists its models.
    #[tokio::test]
    async fn offering_models_asks_the_agent_for_a_forced_refresh() {
        let request = force_refresh_request("corp");
        assert_eq!(request.method.as_ref(), "fuigo/models/list");
        let params: serde_json::Value = serde_json::from_str(request.params.get()).unwrap();
        assert_eq!(
            params,
            serde_json::json!({ "refresh": "force", "provider": "corp" })
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = offer_models("no-such-provider", &tx).await;
        assert!(out.contains("Unknown provider"), "{out}");
        assert!(
            rx.try_recv().is_err(),
            "a provider that does not exist forces nothing"
        );
        let _ = offer_models("openai", &tx).await;
        let sent = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
            .await
            .expect("a request is sent");
        assert!(sent.is_some());
    }

    #[test]
    fn only_a_command_that_names_no_model_offers_the_list() {
        let request = |op| ProviderWriteRequest {
            id: "corp".into(),
            op,
            config_path: PathBuf::new(),
        };
        assert_eq!(
            request(ProviderOp::Show).offers_models().as_deref(),
            Some("corp")
        );
        assert!(request(anthropic_preset("m")).offers_models().is_none());
    }

    // ---- R-221 ----

    /// R-221 (1): a typed address on another origin takes no credential with it but the one typed for it. Every
    /// setting that would be sent there refuses the edit by name, and the file stays as it was.
    #[test]
    fn an_address_change_never_carries_an_old_credential_to_another_origin() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::an_address_change_never_carries_an_old_credential_to_another_origin",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        let vars = [("NEW_KEY", "v"), ("OLD_KEY", "v")];
        let provider = "[model_providers.corp]\nbase_url = \"https://old.example/v1\"\n";
        let model = "[model.big]\nmodel_provider = \"corp\"\n";
        for (text, named) in [
            (format!("{provider}api_key = \"old-secret\"\n"), "api_key"),
            (
                format!("{provider}auth = {{ command = \"old-secret\" }}\n"),
                "auth",
            ),
            (
                format!("{provider}auth_provider = \"helper\"\n"),
                "auth_provider",
            ),
            (
                format!("{provider}extra_headers = {{ x-api-key = \"old-secret\" }}\n"),
                "extra_headers",
            ),
            (
                format!("{provider}env_http_headers = {{ x-api-key = \"OLD_KEY\" }}\n"),
                "env_http_headers",
            ),
            (
                format!("{provider}query_params = {{ key = \"old-secret\" }}\n"),
                "query_params",
            ),
            (
                format!("{provider}env_key = \"NEW_KEY\"\n{model}env_key = \"OLD_KEY\"\n"),
                "[model.big].env_key",
            ),
            (
                format!("{provider}env_key = \"NEW_KEY\"\n{model}api_key = \"old-secret\"\n"),
                "[model.big].api_key",
            ),
            (
                format!(
                    "{provider}env_key = \"NEW_KEY\"\n{model}extra_headers = {{ x-api-key = \"old-secret\" }}\n"
                ),
                "[model.big].extra_headers",
            ),
        ] {
            std::fs::write(&path, &text).unwrap();
            let error =
                run_planned(&path, "corp https://new.example/v1 NEW_KEY", &vars).expect_err(&text);
            assert!(error.contains(named), "{named}: {error}");
            assert!(!error.contains("old-secret"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }

        // The entry's own variable does not follow either, unless it is typed again for the new address.
        let text = format!("{provider}env_key = \"OLD_KEY\"\n");
        std::fs::write(&path, &text).unwrap();
        let error = run_planned(&path, "corp https://new.example/v1", &vars).unwrap_err();
        assert!(error.contains("env_key"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        run_planned(&path, "corp https://new.example/v1 OLD_KEY", &vars).unwrap();

        // A model with an address of its own is not moved, so its credential is no obstacle.
        std::fs::write(
            &path,
            format!(
                "{provider}env_key = \"OLD_KEY\"\n{model}base_url = \"https://own.example/v1\"\napi_key = \"own\"\n"
            ),
        )
        .unwrap();
        run_planned(&path, "corp https://new.example/v1 NEW_KEY", &vars).unwrap();

        // The same origin: untouched by the rule, whatever the entry holds.
        std::fs::write(
            &path,
            format!("{provider}extra_headers = {{ x-api-key = \"k\" }}\nenv_key = \"OLD_KEY\"\n"),
        )
        .unwrap();
        run_planned(&path, "corp https://old.example/v2", &vars).unwrap();
        assert_eq!(
            table_at(&path)["model_providers"]["corp"]["base_url"].as_str(),
            Some("https://old.example/v2")
        );
    }

    /// The vendor's variable goes to another address only when the user names it for that address.
    #[test]
    fn a_vendor_key_goes_to_a_typed_address_only_when_it_is_named() {
        let vars = [("OPENAI_API_KEY", "sk\x2dtest-openai-key-0123456789")];
        let proxy = "https://proxy.example/v1";
        for id in ["openai", "OpenAI"] {
            let error = plan(id, &[proxy], &Providers::new(), env(&vars)).unwrap_err();
            assert!(error.contains("OPENAI_API_KEY"), "{error}");
            assert!(
                plan(
                    id,
                    &[proxy, "OPENAI_API_KEY"],
                    &Providers::new(),
                    env(&vars)
                )
                .is_ok()
            );
        }
    }

    /// R-221 (2): a key typed where the model or the provider belongs is refused, and not repeated.
    #[test]
    fn a_key_typed_as_a_model_id_is_refused_and_not_echoed() {
        for args in [
            "openai sk\x2dproj-pasted0123456789abcdef",
            concat!("groq gsk_", "pasted0123456789abcdef"),
            "mistral pasted0123456789abcdef0123456789",
            "sk\x2dproj-pasted0123456789abcdef",
            "grok-subscription xai\x2dpasted0123456789abcdef",
        ] {
            let CommandResult::Error(out) = run(args) else {
                panic!("not refused: {args}");
            };
            assert!(!out.contains("pasted"), "{out}");
            assert!(out.contains("looks like a key"), "{out}");
        }
    }

    /// R-221 (6): the 1.0.50 answer for a config.toml that does not parse, from the command itself.
    #[test]
    fn an_unparseable_config_is_named_with_its_path_by_the_command() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::an_unparseable_config_is_named_with_its_path_by_the_command",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        std::fs::write(&path, "this is = = not toml").unwrap();
        let out = message(run("anthropic claude-x"));
        assert!(out.contains(&path.display().to_string()), "{out}");
        assert!(out.contains("not valid TOML"), "{out}");
        assert!(out.contains("will not overwrite"), "{out}");
    }

    #[test]
    fn an_edit_keeps_the_comment_beside_a_replaced_value() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::an_edit_keeps_the_comment_beside_a_replaced_value",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        std::fs::write(
            &path,
            "[model_providers.corp]\nbase_url = \"http://old.example/v1\" # the office proxy\nenv_key = \"K\"\n",
        )
        .unwrap();
        let out = run_planned(&path, "corp http://old.example/v2", &[]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"http://old.example/v2\" # the office proxy"),
            "{text}"
        );
        // And an address that is not encrypted says so.
        assert!(out.contains("not encrypted"), "{out}");
    }

    /// The agent runs a command-auth provider's helper; the pager does not run it as well.
    #[tokio::test]
    async fn the_pager_leaves_a_command_auth_helper_to_the_agent() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::the_pager_leaves_a_command_auth_helper_to_the_agent",
        ) else {
            return;
        };
        let ran = home.as_path().join("ran");
        std::fs::write(
            home.as_path().join("config.toml"),
            format!(
                "[model_providers.corp]\nbase_url = \"http://127.0.0.1:9/v1\"\n\
                 [model_providers.corp.auth]\ncommand = \"touch '{}'; printf tok-0123456789\"\n",
                ran.display()
            ),
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agent = tokio::spawn(async move {
            let mut requests = 0;
            while rx.recv().await.is_some() {
                requests += 1;
            }
            requests
        });
        let out = offer_models("corp", &tx).await;
        drop(tx);
        assert!(out.contains("No model list from corp"), "{out}");
        assert_eq!(agent.await.unwrap(), 1, "one forced refresh is sent");
        assert!(!ran.exists(), "the pager itself ran the helper");
    }

    /// R-221 (7): an address that is not encrypted is saved with its warning, and no key is sent to it unasked.
    #[tokio::test]
    async fn no_model_list_is_asked_for_over_plain_http() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::no_model_list_is_asked_for_over_plain_http",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        let out = run_planned(
            &path,
            "gateway http://gw.example/v1 GW_KEY",
            &[("GW_KEY", "v")],
        )
        .unwrap();
        assert!(out.contains("not encrypted"), "{out}");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = offer_models("gateway", &tx).await;
        assert!(out.contains("No model list was asked for"), "{out}");
        assert!(rx.try_recv().is_err(), "and the agent is not asked either");
    }

    /// R-221 (1) for Vertex AI: the `gcloud` command does not follow to another host.
    #[test]
    fn a_gcloud_token_does_not_follow_to_another_host() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::a_gcloud_token_does_not_follow_to_another_host",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        run_planned(&path, "vertex google/m my-project global", &[]).unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = run_planned(&path, "vertex https://other.example/v1", &[]).unwrap_err();
        assert!(error.contains("[model_providers.vertex].auth"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    // ---- R-237 ----

    /// Every write path goes through the one check: filling in a built-in's address, binding a model, typing an address.
    #[test]
    fn no_write_path_moves_an_old_credential_to_another_origin() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::no_write_path_moves_an_old_credential_to_another_origin",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        let vars = [("OPENAI_API_KEY", "sk\x2dtest-openai-key-0123456789")];
        let openai = "[model_providers.openai]\nenv_key = \"OPENAI_API_KEY\"\n";
        let corp = "[model_providers.corp]\nbase_url = \"https://corp.example/v1\"\nenv_key = \"CORP_KEY\"\n";
        let other =
            "[model_providers.other]\nbase_url = \"https://other.example/v1\"\nenv_key = \"O\"\n";
        for (text, command, named) in [
            // The preset fills in the address an entry left out: the bound model's own key would follow.
            (
                format!(
                    "{openai}[model.work]\nmodel_provider = \"openai\"\napi_key = \"old-secret\"\n"
                ),
                "openai gpt-4o",
                "[model.work].api_key",
            ),
            (
                format!("{openai}extra_headers = {{ x-api-key = \"old-secret\" }}\n"),
                "openai gpt-4o",
                "[model_providers.openai].extra_headers",
            ),
            // Binding moves the model itself to another provider's address.
            (
                format!(
                    "{corp}{other}[model.work]\nmodel_provider = \"other\"\napi_key = \"old-secret\"\n"
                ),
                "corp work",
                "api_key",
            ),
            (
                format!(
                    "{corp}{other}[model.work]\nmodel_provider = \"other\"\nextra_headers = {{ x-api-key = \"old-secret\" }}\n"
                ),
                "corp work",
                "extra_headers",
            ),
            // A typed address.
            (
                format!(
                    "{openai}[model.work]\nmodel_provider = \"openai\"\napi_key = \"old-secret\"\n"
                ),
                "openai https://proxy.example/v1 OPENAI_API_KEY",
                "[model.work].api_key",
            ),
        ] {
            std::fs::write(&path, &text).unwrap();
            let error = run_planned(&path, command, &vars).expect_err(command);
            assert!(error.contains(named), "{command}: {error}");
            assert!(!error.contains("old-secret"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{command}");
        }

        // The vendor's own variable at the vendor's own address is what the preset is for.
        std::fs::write(&path, openai).unwrap();
        run_planned(&path, "openai gpt-4o", &vars).unwrap();
        // And a model moves freely when it brings no credential.
        std::fs::write(
            &path,
            format!("{corp}{other}[model.work]\nmodel_provider = \"other\"\n"),
        )
        .unwrap();
        run_planned(&path, "corp work", &[]).unwrap();
    }

    /// R-237 (3): an empty table is an entry without a credential: the address is written and no key is invented.
    #[test]
    fn an_empty_entry_takes_an_address_and_stays_without_a_key() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::an_empty_entry_takes_an_address_and_stays_without_a_key",
        ) else {
            return;
        };
        let path = home.as_path().join("config.toml");
        std::fs::write(&path, "[model_providers.corp]\n").unwrap();
        let out = run_planned(&path, "corp http://127.0.0.1:8000/v1", &[]).unwrap();
        assert!(out.contains("credential: none"), "{out}");
        let corp = table_at(&path)["model_providers"]["corp"].clone();
        assert_eq!(corp["base_url"].as_str(), Some("http://127.0.0.1:8000/v1"));
        for key in ["env_key", "api_key", "auth"] {
            assert!(corp.get(key).is_none(), "{key}");
        }
    }

    /// An `env` table holds settings as well as credentials: only a variable named like a credential is taken from it, and
    /// an address, a provider's name or a model a provider listed is never a secret, wherever the configuration says it.
    #[test]
    fn ordinary_words_the_config_also_says_are_not_secrets() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "slash::commands::provider::tests::ordinary_words_the_config_also_says_are_not_secrets",
        ) else {
            return;
        };
        std::fs::write(
            home.as_path().join("config.toml"),
            "[mcp_servers.docs]\ncommand = \"docs\"\n\
             [mcp_servers.docs.env]\nMODE = \"anthropic\"\nAPI_URL = \"https://api.example/v1\"\n\
             DOCS_TOKEN = \"docs-token-value\"\n\
             [model_providers.corp]\nbase_url = \"https://corp.example/v1\"\nenv_key = \"CORP_KEY\"\n\
             extra_headers = { x-model = \"vendor-large-2\", referer = \"https://app.example/home\", \
             x-vendor = \"openrouter\", x-auth = \"held-header-value\" }\n",
        )
        .unwrap();
        key_models::write_cached_model_ids(home.as_path(), "corp", &["vendor-large-2".to_owned()])
            .unwrap();
        for ordinary in [
            "/provider anthropic",
            "/provider openrouter",
            "/provider gateway https://api.example/v1 GW_KEY",
            "/provider gateway https://app.example/home GW_KEY",
            "/provider corp vendor-large-2",
        ] {
            let out = format!("{:?}", run(ordinary.trim_start_matches("/provider ")));
            assert!(!out.contains("looks like a key"), "{ordinary}: {out}");
            assert!(!may_hold_a_key(ordinary), "{ordinary}");
        }
        for secret in ["docs-token-value", "held-header-value"] {
            let line = format!("corp {secret}");
            assert!(message(run(&line)).contains("looks like a key"), "{secret}");
            assert!(may_hold_a_key(&format!("/provider {line}")), "{secret}");
        }
    }
}
