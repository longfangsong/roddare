# PRD 0005: Official continuous deployment

Status: Draft, requirements agreed 2026-12-17, revised 2026-12-18

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

An operator keeps **Stack** files in version control. Today, getting a change from the repository into the cluster means going to the cluster by hand: running the submission command or pasting the file into the web interface after every change. That is easy to forget, and the cluster and the repository drift apart.

PRD 0001 says the programmatic interface is there so that CI and **Services** can operate the cluster. An official continuous deployment tool, comparable to what operators build around other orchestrators, should watch the repository and submit **Stacks** on the operator's behalf (issue #26, under issue #24).

## Solution

roddare offers an official continuous deployment **Service**, which the operator installs like any other **Service**. It is not a new cluster concept: it is an ordinary **Service** that uses the cluster API and the SDK (PRD 0003), with no special support in the core.

A continuous deployment **Service** is pointed at one git repository over HTTPS and polls it. **Stack** files are the `*.yaml` and `*.yml` files under one path of the repository, and each of them is one **Stack**. Every poll submits them to the cluster as the **Desired state**. The repository is the source of truth: each poll applies the files as they are, so changes made elsewhere to the same **Services** are overwritten, and the cluster is pulled back to what the repository says.

It does not build images: it deploys images that are already in a registry. It does not manage its own declaration: the operator installs it once, and it deploys the rest. A failed deployment is reported in its logs, not rolled back automatically. Polling is the first trigger; webhooks are a future requirement.

This version rests on three core capabilities, which are implemented first:

- submitting a declaration file — create what is new and replace what it declares (PRD 0007);
- **Secrets** whose values reach a **Service** as environment variables, with replacing one restarting its referencing **Services** (PRD 0001 stories 57–61);
- **Declared Files** — content declared inline in a **Service** and mounted read-only into its **Instance** (PRD 0006), which is how the continuous deployment **Service** carries its own `config.yaml`.

**Events** are not part of this version: results go to the **Service**'s logs only.

## User Stories

### Installing and running

1. As an operator, I want the official continuous deployment tool to be installed like any other **Service**, so that I learn nothing new to use it.
2. As an operator, I want it to be an ordinary **Service** that uses the cluster API, so that it needs no special support in the core.
3. As an operator, I want it not to manage its own declaration, so that installing it is a separate one-time act and it cannot remove itself.
4. As an operator, I want its own declaration to live in a **Stack** that it does not deploy, so that submitting the deployed **Stacks** can never take it down.
5. As an operator, I want to install several continuous deployment **Services**, one per repository, so that several repositories can be deployed.
6. As an operator, I want it to keep running while the **Coordinator** is down and resume when it returns, so that a management problem does not lose deployments.

### Configuring

7. As an operator, I want its settings in a `config.yaml` declared as a **Declared File** inside its own declaration, so that its configuration travels with the **Desired state** like everything else.
8. As an operator, I want to set the repository address, the branch, the path to the **Stack** files and the polling interval there, so that one file says everything about what it deploys.
9. As an operator, I want the configuration read once when the **Instance** starts, so that there is no second, hot-reloading configuration rule.
10. As an operator, I want a change to the configuration to take effect by editing the declaration, so that changing it is the same act as installing it.

### Connecting to a repository

11. As an operator, I want to point a continuous deployment **Service** at one git repository over HTTPS, so that I know which repository it deploys.
12. As an operator, I want to choose the branch and the path to the **Stack** files, so that it deploys the part of the repository I mean.
13. As an operator, I want the path to be a directory and every `*.yaml` / `*.yml` file under it to be a **Stack** file, so that I do not maintain a list of files.
14. As an operator, I want a **Stack**'s name to come from inside its file rather than from the file name, so that renaming a file does not remove and recreate the **Stack**.
15. As an operator, I want private repositories supported with a **Secret**, so that my **Stack** files can stay private.
16. As an operator, I want that **Secret** to hold `username` and `password` (a token goes in `password`) and to reach the **Service** as environment variables, so that I already know the shape of a **Secret**.
17. As an operator, I want a public repository to need no **Secret**, so that the common case has no credential to manage.
18. As an operator, I want replacing that **Secret** to take effect without reinstalling, so that rotating repository credentials is one step.
19. As an operator, I want an unreachable repository, a missing branch or a missing path to be reported with a reason, so that I notice a broken credential or address.

### Finding and submitting the Stack files

20. As an operator, I want the **Stack** files submitted to the cluster as the **Desired state**, so that committing a change deploys it.
21. As an operator, I want the repository to be the source of truth, so that the cluster is pulled back to what the repository says on every poll.
22. As an operator, I want changes made outside the repository to the same **Services** to be overwritten by the next poll, so that there is one rule for drift.
23. As an operator, I want **Services** outside the deployed **Stacks** to be left untouched, so that one repository cannot damage unrelated **Services**.
24. As an operator, I want each **Stack** file submitted on its own, so that one invalid file does not stop the others.
25. As an operator, I want a **Stack** file that is invalid or rejected to be reported with a reason and to leave the previous state serving, so that a typo does not take **Services** down.
26. As an operator, I want a deleted **Stack** file to remove its **Stack** and its **Services**, so that removing a file from the repository undeploys it.
27. As an operator, I want an unreachable repository, a missing branch or a missing path to remove nothing, so that a typo in the configuration does not tear everything down.
28. As an operator, I want two files declaring the same **Stack** name to be an error that skips that poll, so that the choice between them is mine and not a guess.
29. As an operator, I want it to deploy images that are already in a registry and not build images, so that there is no build step to maintain.
30. As an operator, I want it to use the cluster API without an **Access key**, so that I do not manage a credential for it.
31. As an operator, I want two continuous deployment **Services** pointed at the same **Stack** to be allowed with the last submission winning, so that I do not have to coordinate them.

### Seeing results

32. As an operator, I want each deployment attempt written to the continuous deployment **Service**'s logs, so that I can see when and what was deployed.
33. As an operator, I want a failed attempt written with a reason, so that I notice a repository or declaration problem.
34. As an operator, I want a deployment counted as successful when the **Stack** is accepted and its **Services** converge, so that "deployed" means what I expect.
35. As an operator, I want convergence watched for a bounded window (two minutes) and an unconverged **Service** reported with its name and reason, so that a bad image is noticed without waiting forever.
36. As an operator, I want a failed deployment not rolled back automatically, so that the cluster never flips between versions without my decision.
37. As an operator, I want a log line only when the repository content changes or a result changes, so that polling every minute does not flood the log.
38. As an operator, I want results only in logs and not pushed to me, so that notifications stay my choice.

### Triggering

39. As an operator, I want the repository polled periodically, so that deployments need no inbound access to the cluster.
40. As an operator, I want to set how often it polls, with a default of 60 seconds, so that I can trade timeliness against noise.
41. As an operator, I want a poll right after it starts and a retry at the same interval after a failure, so that a first deploy or a recovered repository does not wait a whole interval.
42. As an operator, I want a webhook trigger in the future, so that a push can deploy without waiting for the next poll.

## Testing Plans

- **Deploy**: committing a new **Stack** file leads to its **Services** running in the cluster.
- **Drift**: a change made through the command line or web interface to a **Stack**'s **Service** is overwritten on the next poll.
- **Isolation**: **Services** outside the deployed **Stacks** are untouched.
- **Bad input**: an invalid **Stack** file is reported in the logs with a reason, leaves the previous **Services** running, and does not stop the other **Stack** files from being submitted.
- **Deletion**: removing a **Stack** file removes its **Stack** and **Services**; an unreachable repository or a missing path removes nothing and is reported.
- **Duplicate names**: two files declaring the same **Stack** name skip that poll and are reported.
- **Configuration**: the settings come from `config.yaml` as a **Declared File**; editing it takes effect after the restart it causes.
- **Private repository**: credentials from a **Secret**'s environment variables work, and replacing the **Secret** takes effect.
- **Unreachable repository**: reported with a reason; polling continues.
- **Result**: a successful deployment is logged when its **Services** converge within the window; an unconverged **Service** is logged with its name and reason; a failure is not rolled back.
- **Log noise**: a poll with unchanged content and unchanged result writes nothing.
- **Instances**: two continuous deployment **Services** deploy two repositories independently; pointing two at the same **Stack** is allowed.
- **No build**: only images already in a registry are deployed.
- **Self-management**: removing the deployed **Stack** does not remove the continuous deployment **Service**, because its declaration lives in another **Stack**.
- **Parity**: the tool uses only the programmatic interface available to any **Service**, and no **Access key**.

## Out of Scope

- Building images from source.
- Webhook triggers in this version.
- **Events** in this version: results are written to logs only.
- Automatic rollback or keeping a history of previous **Desired state** versions.
- Managing its own **Service** declaration.
- Notifications beyond its own logs.
- Deploying from sources other than a git repository.
- SSH repositories: HTTPS only.
- More than one repository per continuous deployment **Service**.
- Triggering a poll on demand.

## Further Notes

- The tool is an ordinary **Service**; `CONTEXT.md` gains no new concept for it.
- It depends on PRD 0003 for reaching the cluster API and for the SDK, on PRD 0007 for declaration files, on PRD 0001 for **Secrets**, and on PRD 0006 for **Declared Files**.
- **Stack** files must be a single file per **Stack** with the name inside the file; this constrains the core **Stack** work and is why it is written down here.
- **Secrets** reach a **Service** as environment variables, so a rotated **Secret** reaches the tool through the restart it causes.
- It does not build images because PRD 0001 put building images from source out of scope.
- It does not roll back because PRD 0001 put change history and rollback of the **Desired state** out of scope.
- This is issue #26, under issue #24.
