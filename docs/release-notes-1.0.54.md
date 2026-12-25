# Fuigo 1.0.54 release notes

Fuigo by Murage 1.0.54 is a small maintenance release on top of 1.0.53.

- **More careful handling of answers that a provider ends early.** A step that Fuigo did not run is shown as not run, and
  the model is told so it can try again in smaller steps.
- **For client applications:** such a step carries the marker `fuigo/notRun`. See "A call that was not run" in the
  [agent mode guide](../crates/codegen/fuigo-pager/docs/user-guide/15-agent-mode.md).
- **When Flux Router reports that a reply broke off, Fuigo shows its message** and does not send the same request again.
