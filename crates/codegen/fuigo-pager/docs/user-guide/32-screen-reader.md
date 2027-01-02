# Screen reader (preview)

Start with `fuigo --screen-reader`. Fuigo writes replies, tool activity, decisions and errors as labeled text in your terminal history. Use your terminal's screen reader and review keys.

- Press **F6** to hear the current prompt, choice or question again. You can also enter `/transcript focus` at the prompt.
- Press **F7** or enter `/transcript` to review the conversation. Up and Down move by line, Page Up and Page Down move by entry, Enter repeats a line, and Escape returns to the previous focus. A new question takes focus so you can answer it.
- Edit, send and queue prompts with your usual bindings. Listen for the action, target and selected choice before answering a permission or question. If a key arrives before the choice was written, pause and press it again.

To save the mode, open Settings with **F2** or `/settings`, choose **Default screen mode**, select **Screen reader (preview)** and restart. You can also set `screen_mode = "reader"` under `[ui]` in your user `config.toml`.

Use `/fullscreen` (or `/full`) or `/minimal` to switch the current session to a visual mode. Your draft and queue carry over. Start with `fuigo --fullscreen` to override a saved Reader preference for one launch.

Terminal history can keep conversation text, commands and permission targets after you quit. Keep that in mind on shared or recorded terminals. Media and games use the visual interface. This mode is a preview and terminal and screen reader behavior varies.
