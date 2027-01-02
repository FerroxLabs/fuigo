# Fuigo 1.0.59 release notes

Fuigo by Murage 1.0.59 asks once per app before it uses your desktop and can work in windows behind yours, looks after
tool servers more reliably, and summarizes a long chat before you switch to another kind of model.

## Changes to know about

- **Computer control asks per app.** Fuigo names each app before it first looks at it or types into it, and asks once
  more when a step needs the front of your screen. Computer control stays off until you turn it on with `/computer`.
- **Switching to another kind of model** in a long chat first has the new model summarize it. That is a paid request
  and appears in your usage. If you stop it or it fails, the chat stays on the old model.
- **An existing chat no longer moves to another model** when its own isn't available. It stops and asks you to choose
  one.

## Computer control

- **Works behind your windows** where the app and system allow it, so your own window can stay in front. Some apps
  and menus don't accept clicks or typing in the background; Fuigo then asks to use the front. On a Mac, menus and
  right-clicks always need the front. On Windows, clicking a button behind your window can make its window active.

## Tool servers

- **Each server starts, restarts and reports on its own.** A slow or failing server no longer restarts the others.
- **Accepting a folder's own servers** leaves the servers that already run alone.
- **Clearer errors:** Fuigo says whether a tool call was not sent, or was sent and its result is unknown.

## Models and usage

- **Usage counts failed requests** and summaries too, when the provider reports them.
- **A picture that a provider refuses** is left out of later requests to it, and the chat goes on.
- **Retries respect the provider:** when it says not to repeat a request, Fuigo doesn't.

## Chats and queue

- **Queued messages:** edits are kept when you reopen a waiting message, and two windows on one chat stay in step.
- **Forked chats** keep the plan that belongs to the part you forked.

## Accessibility

- **Screen-reader mode (preview).** Fuigo writes out answers, questions, lists and settings as plain lines. Start
  it with `fuigo --screen-reader`. We'd like to hear from people who use a screen reader every day.

## Fixes

- The first start on some Windows PCs is faster.
- A system certificate store that doesn't answer no longer holds up the start; Fuigo warns you and goes on.
- Many smaller reliability fixes.
