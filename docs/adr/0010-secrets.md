# ADR 0010: Secrets are named values stored by the Coordinator, never returned by the API

Status: Accepted, 2026-12-19

Terms in **bold** are defined in `CONTEXT.md`.

## Context

PRD 0001 stories 57–61 require **Secrets**: values managed apart from **Service** declarations, referenced by name, never readable back through any entry point, with replacing one restarting its referencing **Services**. Sensitive values previously had to sit inline in `--env` (visible in the **Desired state** and `service show`) or in a **Volume** file.

## Decision

1. **Storage.** The Coordinator stores each **Secret**'s name and value in the **Desired state** file (`desired-state.json`) so it can deliver the current value to **Keepers**. The value is never included in a **Secret** view or a **Service** view; only the name (and the Services that reference it) is returned.
2. **Reference.** A **Service**'s `env` value is either a literal string or `{ "secret": "<name>" }`; a **Declared File** has either inline `content` or a `secret` name, exactly one. The **Desired state** keeps the reference. On each heartbeat the Coordinator resolves references to their current values in the copy sent to the **Keeper**; a changed value therefore changes the stamped spec and makes the **Keeper** replace the **Instance**. Non-referencing **Services** are untouched. A **Declared File** resolved from a **Secret** is written readable only by the user the **Instance** runs as.
3. **Missing Secret.** A **Service** referencing a **Secret** that does not exist stays declared and waits with a clear reason; creating the **Secret** places it automatically. Removing a referenced **Secret** returns its **Services** to waiting. A **Secret** referenced by a **Declared File** must fit the **Declared File** size limit when the file is declared and when the **Secret** is created or replaced.
4. **Export.** Exporting the **Desired state** omits **Secret** values (only the **Secret** names and the references from **Services** are written). Rebuilding a cluster therefore requires the operator to resubmit the **Secret** values; this keeps an exported file safe to commit or share.

## Consequences

- `service show` and the API show `{"secret": "name"}` rather than a value, so an Access key or browser view does not expose passwords.
- Secret values travel from the Coordinator to its Keepers in heartbeat responses, like the rest of the assignment.
- Values are stored in plain text where they are needed: in the Coordinator's state file, in the last assignment each Keeper keeps, and with the **Instances** that use them. Only root can read those, so they are as safe as the root account of the **Machine**; encrypting them would only move the question to where the key is kept.
- The gateway's `DYNU_API_KEY` can be supplied by a **Secret** through `--env-secret DYNU_API_KEY=dynu-api-key` and its existing `api_key_env` configuration; the Volume-file option remains.
- Declared Files may be inline and visible, or take their content from a **Secret** and show only the reference; **Secrets** are the way to hold sensitive values.
