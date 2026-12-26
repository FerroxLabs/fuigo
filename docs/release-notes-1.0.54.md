# Fuigo 1.0.54 release notes

Fuigo by Murage 1.0.54 is a small maintenance release on top of 1.0.53.

- **More careful handling of answers that a provider ends early.** When Fuigo does not run a step for that
  reason, it tells the model, which can then try again in smaller steps.
- **For client applications:** such a step carries the marker `fuigo/notRun`. See "A call that was not run" in the
  [agent mode guide](../crates/codegen/fuigo-pager/docs/user-guide/15-agent-mode.md).
- **For programs that start Fuigo with their own home folder:** `FUIGO_SUBSCRIPTIONS_PATH` names the folder with your
  subscription sign-ins, such as ChatGPT, so replies and token renewal work there too. See the
  [authentication guide](../crates/codegen/fuigo-pager/docs/user-guide/02-authentication.md).
- **When Flux Router reports that a reply broke off, Fuigo shows its message** and does not send the same request again.
