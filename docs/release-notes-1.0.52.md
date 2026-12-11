# Fuigo 1.0.52 release notes

1.0.52 is 1.0.51 plus one fix.

## Fix

- **A Flux key saved with `fuigo login` now starts on the model you chose.** Fuigo reads a key from the environment before
  it asks Flux which models exist. A key saved in `auth.json` was read after that, so at start-up Fuigo did not wait for
  the model list, did not use the saved copy of it, and could not find any model that is not built in. The session then
  ran on `flux-auto` and said nothing: the footer showed the model really used, and there was no notice.
  - **Who was affected (1.0.50 and 1.0.51):** a Flux key saved by the sign-in picker, together with a model chosen in
    `config.toml`, with `FUIGO_DEFAULT_MODEL`, or with `/model` followed by quitting and starting again, when that model
    is not one of the four Fuigo has built in. The same
    start-up gap made an editor's `session/load` come back on `flux-auto`, and the session was then saved on it. With
    `FUIGO_MODELS_BASE_URL` set the list was asked for before the key was there, so the first try failed and the next
    one came after 5 seconds.
  - **Not affected:** browser (single sign-on) sign-in, a saved subscription sign-in, and a key in the environment
    (unless the list never arrives).
  - **What changes:** the saved key is now loaded before the start-up fetch and before the saved model list is read; a
    custom models address is not asked before a key is there; and a fallback taken only because the list never loaded
    is not written to the session or to `config.toml`. A model you really pick is saved, as before.
  - **Cost:** a start with a saved key and no model list younger than 5 minutes waits for the list, as it already does
    with a key in the environment: usually a fraction of a second (0.3 s when the list takes 0.2 s), at most about
    5.5 seconds.
  - **What does not change:** if Flux never answers and there is no list from the last 5 minutes, the session still
    starts and can use another model. A set-up with a browser sign-in and a saved key starts as it did in 1.0.51.
  - **Known limits:** if you change the effort while Fuigo is on such a fallback, the fallback model is saved. A browser
    sign-in plus a saved key on a custom models address, and an expired sign-in beside a saved key, work as in 1.0.51.

## Verification

- The complete release gate (lint: fmt, clippy `-D warnings`, lint ratchet, cargo-deny; and the full workspace test suite
  with no network), the terminal (PTY) suite with no network, and the CI checks all ran on the release source.
- With a saved key, a custom models address, a fresh `agent stdio` process and no cached list (median of 10), the first
  turn goes out after 0.15 s instead of 5.1 s.
- 732 of 732 starts used the chosen model when the list came within 3 s or a recent copy of it was saved.
- The fix comes with four new tests in `fuigo-shell` (start-up with a saved key, and an editor `session/load` with a saved
  key); three of the four fail on 1.0.51 and pass with the fix.
