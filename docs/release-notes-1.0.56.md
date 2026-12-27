# Fuigo 1.0.56 release notes

Fuigo by Murage 1.0.56 protects files that change while the AI works, gives apps the model they chose or a clear
refusal, reads PDFs in a separate process, and makes usage counts more complete.

## Changes to know about

- **A file that changed outside Fuigo is no longer overwritten by `write`.** When a file changed after the AI last read
  it, the AI is told and reads it again first.
- **An app that opens a session with a chosen model gets that model or a clear refusal.** When the model is missing or not
  allowed, Fuigo refuses the prompt and says why, instead of quietly answering with a different one. A default from `-m`
  or your settings can still fall back to another model. See the
  [agent mode guide](../crates/codegen/fuigo-pager/docs/user-guide/15-agent-mode.md).
- **Tool servers that are still starting.** The tools of a server that is ready can be used while another one is still
  starting. A tool of a server that is not ready yet is missing until it is.

## Models and usage

- **Built-in web search and memory dreams count in `/usage`,** also when their answer could not be used.
- **A failed compaction gives the right reason.** A usage limit that lifts with time is no longer reported as missing
  credits, and the message says how long to wait when the provider gave a time.
- **Current limits for more models** in the bundled model list.
- **The status line after a reply keeps to the same picture limits** as the reply itself.
- **When OpenAI refuses a ChatGPT sign-in, Fuigo explains why** and offers other models.

## Files, commands and permissions

- **PDFs are read in a separate helper process** with limits on its time and output.
- **Tool folders first in the PATH.** Set `FUIGO_PATH_PREPEND` when you start Fuigo to put your own tool folders first for
  the commands it runs. See the [configuration guide](../crates/codegen/fuigo-pager/docs/user-guide/05-configuration.md).
- **An approval mode that cannot be saved as your default still applies to the session you set it in,** and Fuigo says that
  it is for this session only.
- **Linux: Fuigo notices sleep and wake again** after the system bus dropped its connection.

## Memory

- **Dream can also write a short friction report and suggested fixes.** This is off by default; turn it on with
  `insights = true` under `[memory.dream]`. Nothing is applied for you. See the
  [memory guide](../crates/codegen/fuigo-pager/docs/user-guide/13-memory.md).

## Preview, off by default

- **Continue with ChatGPT,** OpenAI's preview sign-in for apps that run on your own computer. It is switched off in this
  release; the [authentication guide](../crates/codegen/fuigo-pager/docs/user-guide/02-authentication.md) describes it.

## Fixes

- Updated libraries and many smaller reliability fixes.
