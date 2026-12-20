use std::borrow::Cow;
use std::ffi::OsStr;

use sha2::{Digest, Sha256};

use crate::share_types::{KeyInput, ShareKey};

/// Hash the six resolved launch inputs using the host's private salt.
/// The environment contains the final value per platform name from `child_env`.
pub fn share_key(salt: &[u8; 32], input: &KeyInput<'_>) -> ShareKey {
    key_for_platform(salt, input, cfg!(windows))
}

fn key_for_platform(salt: &[u8; 32], input: &KeyInput<'_>, windows: bool) -> ShareKey {
    let mut fields = Fields(Sha256::new());
    fields.bytes(b"fuigo.mcp.share.v1");
    fields.bytes(salt);
    fields.bytes(b"definition");
    fields.bytes(input.named_definition_digest.as_bytes());
    fields.bytes(b"argv");
    fields.list(input.argv.iter().map(|arg| arg.as_os_str()));
    fields.bytes(b"env");
    let mut env: Vec<_> = input
        .env
        .iter()
        .map(|(name, value)| {
            let name = if windows && let Some(name) = name.to_str() {
                Cow::Owned(fuigo_secrets::child_env::windows_env_name_key(name).into())
            } else {
                Cow::Borrowed(name.as_os_str())
            };
            (name, value)
        })
        .collect();
    env.sort_unstable();
    // One value per platform name, as `child_env` returns them: a repeated folded name would make the key depend on
    // the order of the caller's list.
    debug_assert!(
        env.windows(2).all(|pair| pair[0].0 != pair[1].0),
        "share_key needs one value per platform environment name"
    );
    fields.count(env.len());
    for (name, value) in env {
        fields.native(&name);
        fields.native(value);
    }
    fields.bytes(b"cwd");
    fields.native(input.cwd.as_os_str());
    fields.bytes(b"sandbox");
    fields.bytes(input.sandbox.profile.as_bytes());
    fields.list(input.sandbox.read_roots.iter().map(|path| path.as_os_str()));
    fields.list(
        input
            .sandbox
            .write_roots
            .iter()
            .map(|path| path.as_os_str()),
    );
    fields.list(input.sandbox.network_limits.iter().map(OsStr::new));
    fields.bytes(b"account");
    fields.bytes(input.account.id.as_bytes());
    fields.bytes(input.account.endpoint.as_bytes());
    if let Some(tenant) = &input.account.tenant {
        fields.bytes(b"some");
        fields.bytes(tenant.as_bytes());
    } else {
        fields.bytes(b"none");
    }
    ShareKey(fields.0.finalize().into())
}

struct Fields(Sha256);

impl Fields {
    fn count(&mut self, len: usize) {
        self.0.update((len as u64).to_le_bytes());
    }

    fn bytes(&mut self, field: &[u8]) {
        self.count(field.len());
        self.0.update(field);
    }

    fn native(&mut self, field: &OsStr) {
        self.bytes(field.as_encoded_bytes());
    }

    fn list<'a>(&mut self, values: impl ExactSizeIterator<Item = &'a OsStr>) {
        self.count(values.len());
        for value in values {
            self.native(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share_types::{ShareAccount, ShareSandbox};
    use std::path::Path;

    fn with_input(test: impl FnOnce(KeyInput<'_>)) {
        test(KeyInput {
            named_definition_digest: "example\0approved",
            argv: &["/bin/npx".into(), "fixture".into(), "ab".into(), "c".into()],
            env: &[
                ("PATH".into(), "/bin".into()),
                ("öAuth".into(), "value".into()),
            ],
            cwd: Path::new("/work"),
            sandbox: &ShareSandbox {
                profile: "confined".into(),
                read_roots: vec!["/read".into()],
                write_roots: vec!["/write".into()],
                network_limits: vec!["loopback".into()],
            },
            account: &ShareAccount {
                id: "synthetic-account".into(),
                endpoint: "https://example.invalid".into(),
                tenant: None,
            },
        });
    }

    const SALT: [u8; 32] = [42; 32];

    #[test]
    fn changes_to_each_child_input_split_the_key() {
        with_input(|input| {
            let key = share_key(&SALT, &input);
            assert!(key != share_key(&[43; 32], &input));
            let differs = |input: &KeyInput<'_>| assert!(key != share_key(&SALT, input));

            let mut changed = KeyInput { ..input };
            changed.named_definition_digest = "other\0approved";
            differs(&changed);
            changed.named_definition_digest = "example\0different";
            differs(&changed);
            changed.named_definition_digest = input.named_definition_digest;

            let program = [
                "/usr/bin/npx".into(),
                "fixture".into(),
                "ab".into(),
                "c".into(),
            ];
            let args = ["/bin/npx".into(), "fixture".into(), "a".into(), "bc".into()];
            changed.argv = &program;
            differs(&changed);
            changed.argv = &args;
            differs(&changed);
            changed.argv = input.argv;

            let env = [("PATH".into(), "/usr/bin".into()), input.env[1].clone()];
            changed.env = &env;
            differs(&changed);
            changed.env = input.env;
            changed.cwd = Path::new("/elsewhere");
            differs(&changed);
        });
    }

    #[test]
    fn each_sandbox_and_account_field_is_part_of_the_key() {
        with_input(|input| {
            let key = share_key(&SALT, &input);
            let sandbox_key =
                |sandbox: &ShareSandbox| share_key(&SALT, &KeyInput { sandbox, ..input });
            let mut sandbox = input.sandbox.clone();
            sandbox.profile = "relaxed".into();
            assert!(key != sandbox_key(&sandbox));
            sandbox.clone_from(input.sandbox);
            sandbox.read_roots.push("/other".into());
            assert!(key != sandbox_key(&sandbox));
            sandbox.clone_from(input.sandbox);
            sandbox.write_roots.push("/other".into());
            assert!(key != sandbox_key(&sandbox));
            sandbox.clone_from(input.sandbox);
            sandbox.network_limits.push("none".into());
            assert!(key != sandbox_key(&sandbox));

            let account_key =
                |account: &ShareAccount| share_key(&SALT, &KeyInput { account, ..input });
            let mut account = input.account.clone();
            account.id = "other".into();
            assert!(key != account_key(&account));
            account.clone_from(input.account);
            account.endpoint = "https://other.invalid".into();
            assert!(key != account_key(&account));
            account.clone_from(input.account);
            account.tenant = Some("tenant".into());
            assert!(key != account_key(&account));
            account.tenant = Some(String::new());
            assert!(key != account_key(&account));
        });
    }

    #[test]
    fn final_env_values_are_sorted_and_missing_differs_from_empty() {
        with_input(|input| {
            let mut input = KeyInput { ..input };
            let key = share_key(&SALT, &input);
            let final_env = [
                (String::from("öAuth").into(), String::from("value").into()),
                input.env[0].clone(),
            ];
            let empty = [input.env[0].clone(), ("öAuth".into(), "".into())];
            input.env = &final_env;
            assert!(key == share_key(&SALT, &input));
            input.env = &empty;
            let with_empty = share_key(&SALT, &input);
            input.env = &empty[..1];
            assert!(with_empty != share_key(&SALT, &input));
        });
    }

    #[test]
    fn env_names_follow_the_platform_rule() {
        with_input(|input| {
            let alternate = KeyInput {
                env: &[
                    ("Path".into(), "/bin".into()),
                    ("ÖAUTH".into(), "value".into()),
                ],
                ..input
            };
            assert!(
                key_for_platform(&SALT, &input, true) == key_for_platform(&SALT, &alternate, true)
            );
            assert!(
                key_for_platform(&SALT, &input, false)
                    != key_for_platform(&SALT, &alternate, false)
            );
        });
    }

    /// Share-a N3: names that fold to one Windows name must arrive deduplicated (`child_env`), never both.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "one value per platform environment name")]
    fn repeated_folded_env_names_are_a_caller_bug() {
        with_input(|input| {
            let repeated = KeyInput {
                env: &[("PATH".into(), "/a".into()), ("Path".into(), "/b".into())],
                ..input
            };
            key_for_platform(&SALT, &repeated, true);
        });
    }

    #[cfg(unix)]
    #[test]
    fn native_arguments_are_lossless() {
        use std::os::unix::ffi::OsStringExt as _;
        with_input(|input| {
            let mut argv = input.argv.to_vec();
            argv.push(std::ffi::OsString::from_vec(vec![0xfe]));
            let key = share_key(
                &SALT,
                &KeyInput {
                    argv: &argv,
                    ..input
                },
            );
            *argv.last_mut().unwrap() = std::ffi::OsString::from_vec(vec![0xff]);
            assert!(
                key != share_key(
                    &SALT,
                    &KeyInput {
                        argv: &argv,
                        ..input
                    }
                )
            );
        });
    }
}
