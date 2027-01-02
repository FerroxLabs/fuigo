# Computer and Browser Control

Ask Fuigo to "open the draft in Notes and fix the heading" or "check the layout of my local site in a clean browser". The desktop tools `apps` and `computer` work in your open, signed-in windows. Where the system supports it, Fuigo works behind the window you're using. The `agent_browser_*` tools use a separate browser profile for the task, even on a machine without a display.

## Turn it on

Control is off by default. Run `/computer` to check the setting, drivers, browser and macOS permissions. Use `/computer on` or `/computer off`, then start a new session with `/new` because existing sessions keep their tools.

The command saves `screen = true` or `screen = false` under `[toolset]` in `~/.fuigo/config.toml`, following any symbolic link and keeping it in place. Enabling it makes the tools visible to the model. At startup, Fuigo can download an update for an already installed driver. On first use, Fuigo downloads a missing driver only after you say yes.

Cancelling the turn also stops a driver download started by that turn. On Windows, Fuigo retries for up to half a second if another program briefly locks the driver during installation or startup. If a newer driver cannot start, update Fuigo and try again.

## Before you approve

- Fuigo asks to download each missing driver from GitHub. The question includes the version, download size and full address. On macOS, Windows x64 and Linux x64 the desktop driver is cua-driver by Cua AI with small fixes from Ferrox Labs that no official release has yet. Its release page lists the exact changes. Other systems get the official file. Fuigo verifies the file against the checksum shipped with Fuigo. The drivers run outside the shell command sandbox.
- On macOS, grant **Accessibility** and **Screen Recording** (also called **Screen & System Audio Recording**) to the terminal app that started Fuigo. Look under **System Settings → Privacy & Security**. Reopen the terminal if macOS asks.
- In Fuigo's terminal, it asks once per app per task. If a launch opens a different app, Fuigo asks to use that app before looking at it. Opening an app can bring it to the front for a moment. A terminal, file manager or launcher can start and change anything you can. A desktop browser can use the pages and accounts open there. The clean browser has its own approval for the task.
- The prompt names the model provider's host. Open app names can reach the model before approval. After approval, the app's window titles, controls and page content can reach it. The desktop normally uses text. Pictures can reach the model when it requests one or numbered controls are missing.
- Sign in yourself before starting. Keep passwords, password managers and sensitive windows out of view. Never give the model a real password for a web page. The clean browser can fill password fields and take pictures of the page. Use test credentials for login tests. Do not rely on Fuigo to detect password fields or hide secrets. While it does see one in a desktop window, typing and pictures are off for that whole window; clicks and menus still work.
- Fuigo asks before a send, payment, publication, share, deletion or changing terminal command **only if the model declares it**. An undeclared step goes through without that question. Fuigo does not inspect button labels or keystrokes to catch it. A No goes back to the model. A later declared attempt gets another question.
- Always-approve mode skips app, foreground, clean browser and consequence questions. For `-p` and scripts, install interactively first. Access requires an allowing permission rule for the tool (for example `MCPTool(apps)` and `MCPTool(computer)`) or always-approve mode. When nobody is available to answer, an allow rule for `computer` also covers working in front. Declared consequences are refused unless always-approve is on.

## During a task

Fuigo takes the shared desktop lock until the task ends or stops. If another program holds it, wait for that program to finish. If a step needs the front, Fuigo asks once for the rest of the task. You can say No and continue behind your windows or stop. In front, Fuigo uses the real pointer and keyboard, what you type can mix with its input, and pictures can show what lies over the window. After 120 steps Fuigo asks once whether to go on.

If a driver stops answering, Fuigo reports the action as uncertain and does not repeat it. Each desktop request has a two-minute limit that excludes time spent waiting for your approval.

Cancel the turn to stop. If **Stopping** appears, wait. **Stopped** means the driver confirmed the stop. It does not undo a completed step. An uncertain browser action stays flagged through the end of the task, even if you switch to the desktop. Check the window or destination before retrying. If a stop is unconfirmed, check that the mouse buttons and keys are free before answering Yes on the next desktop step. Always-approve skips this check. Stop on macOS has not yet been verified.

## Where screen content goes

**On this computer.** The live terminal receives tool results and shows previews on supported terminals. Fuigo keeps a photo record in `images/screen` inside the local session folder. The terminal tells you where to find it. Look for the first view after opening an app or page, the views before and after a question, and the last view of the task. File names can include the app or site. The folder can also contain thumbnail previews and text notes explaining missing pictures. Fuigo reuses available pictures, including ones held back from the model. Saving a picture for the record never sends it to the provider. Deleting the local session removes the folder. After a crash, Fuigo cleans up unused temporary profiles and captures the next time it checks the drivers, while keeping your photo record.

**At the model provider.** Fuigo keeps the driver's replies for the model in memory. Only the main conversation at the original provider endpoint can reuse them. Changing endpoints ends the screen task. If a step is in progress, finish or stop it before switching. The new provider sees `[Screen content withheld]` in place of earlier results. Its own screen tasks follow the usual permission settings. Restarting Fuigo leaves the note in saved chat history. Local photos stay on disk and are never sent just to restore history.

**Outside the conversation.** Saved tool updates keep the step and status. Fuigo leaves the driver's pictures, window titles, controls and page text out of sharing, sync, exports, feedback, traces, telemetry, title generation, summaries, subagent handovers and learning. Remote control shows no screen results. Answer screen questions in the terminal.

**What you and the model write stays in chat.** A reply quoting a title or describing a page can still be shared, synced, summarized or sent to a different provider. The same applies to text you paste, files you attach yourself and the model's tool arguments. Review the conversation before sharing it.

## Limits

- Use Chrome or Chromium in a standard install location for clean web tasks. Fuigo also finds Chrome and Edge in `~/Applications` on macOS and in the Program Files and `LocalAppData` folders on Windows. This browser has no uploads, downloads, arbitrary scripts, saved flows or access to your usual profile. For a signed-in page, ask to use your desktop browser.
- Desktop control needs a graphical session. Wayland may restrict window access and input. Windows on ARM has no clean browser driver.
- On Linux X11, typing, browsers and some menus usually need the front. On Windows, typing into some apps, menus and shortcuts may need the front. Clicking a button behind other windows can make its window active. Some apps ignore those clicks, so Fuigo looks again and may ask to use the front. On macOS, some menus and pop-ups may need the front.
- In Murage, questions and permission settings come from the host.
