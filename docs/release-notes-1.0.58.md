# Fuigo 1.0.58 release notes

Fuigo by Murage 1.0.58 makes fewer model requests, shows model lists sooner, and keeps what you type, your pictures and
your chat history safe when you stop, fork or reopen a chat.

## Changes to know about

- **Fewer model requests.** In apps that run Fuigo over ACP, the short summary and the title refresh after an answer are
  only made when the app asks for them. The Fuigo terminal app works as before.
- **Overloaded models:** Fuigo waits out a short overload and tells you so. You can stop the wait at any time.
- **Cut answers:** once an answer has started, Fuigo asks for it again at most twice.

## Models

- **Model lists appear as they arrive,** so one slow provider no longer holds up the others.
- **The built-in Flux model list is up to date.** Saved picks keep working.

## Typing, pictures and chats

- **Send Now** also works while a conversation is being summarized, and several queued messages are all sent, in order.
- **Drafts stay:** text and pictures are kept when a chat can't be opened or a hook blocks a prompt.
- **Stop answers at once** and gives you back the messages that had not been sent.
- **Forked chats** get their own copy of the pictures they need. Messages with only a picture are kept.
- **Reopened chats show every row,** also when other chats are busy.

## Skills and tools

- **Shared skills** are found when only a link to them is ignored by Git.
- **A tool server's answer is kept** when the server closes right after sending it.

## Fixes

- Many smaller reliability fixes.
