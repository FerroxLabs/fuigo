---
name: generate-rule
description: Write a project or user rule file (a Markdown file with optional frontmatter) from the user's description. Use when the user types /generate-rule, or asks to create a rule file for Fuigo.
argument-hint: "[--project|--user] [name]"
disable-model-invocation: true
---

# Generate a rule

Create one rule file. Arguments: `$ARGUMENTS`

## 1. Scope and name

- `--project` (the default): write `.fuigo/rules/<name>.md` in the repository root (the folder with `.git`, or the
  current folder outside a repository).
- `--user`: write `$FUIGO_HOME/rules/<name>.md` (default `~/.fuigo/rules/<name>.md`).
- `<name>` is a short lowercase slug (letters, digits, `-`). If none was given, ask the user what the rule is about
  and propose one. Never overwrite an existing file: if it exists, say so and ask for another name.

## 2. Ask what the rule says, then pick how it applies

Ask the user for the instruction in their own words if they have not given it. Then choose one frontmatter shape:

| The rule should... | Frontmatter |
|---|---|
| apply to every session | none |
| apply only when files matching a pattern are touched | `paths:` list of globs, e.g. `paths:` then `  - "src/**/*.ts"` |

Do not add keys the user did not need. A rule with no frontmatter is always on.
In a `.md` rule, a `description:` line does not change when it loads: the rule is still loaded in every session.

## 3. Write it

- Short, specific, actionable lines; no copy of the README.
- Create the folder if needed, then write the file with the file tools.
- Say the path you wrote and how the rule applies. Do not run any other command and do not edit other files.
