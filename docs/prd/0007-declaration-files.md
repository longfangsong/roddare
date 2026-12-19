# PRD 0007: Declaration files

Status: Draft, requirements agreed 2026-12-19

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

I keep what my cluster should run in version control, as files. Today the only way to submit anything is a one-line command: `roddare service run`, `roddare volume create`, `roddare secret set`. A script of those commands can stand a cluster up, but there is no file to review, nothing to commit that says what the cluster is, no way to see what a change would do before doing it, no way to take down what a file declared in one act, and no way to read back what the cluster currently holds.

I have used Kubernetes, where `kubectl apply -f` and `kubectl delete -f` do this. What I do not want is what comes with them: labels and annotations to mark ownership, a last-applied record to merge against, a namespace or project to group things under, and a diff algorithm I have to reason about.

## Solution

A **declaration file** is a YAML file declaring any number of **Services**, **Tasks** and **Volumes**: one document per object, each naming itself and saying what kind of object it is.

- `roddare apply -f app.yml` creates the objects that are not in the cluster and replaces the ones that are, as a whole. It never removes anything.
- `roddare delete -f app.yml` removes the objects the file names, as a whole.
- `roddare apply -f app.yml --dry-run` previews what would be added and changed.
- `roddare export` writes the whole **Desired state** as a file of the same shape.

A file is a batch, not a thing the cluster holds. Nothing records which file declared an object, no group object exists, and a **Service** declared in a file is the same **Service** a one-line command makes. A declaration in a file is complete: what the file leaves out of an object it names, the cluster drops; what the file leaves out entirely, the cluster does not touch.

## User Stories

### Declaring a file

1. As an operator, I want to declare any number of **Services**, **Tasks** and **Volumes** in one file, so that related things live together in version control.
2. As an operator, I want each object in a file to name itself and say what kind of object it is, so that a file can be read in any order and a single object can live in a file of its own.
3. As an operator, I want the order of objects in a file to be irrelevant, so that I never have to remember which comes first.
4. As an operator, I want a **Service** or **Task** in a file to mount a **Volume** the same file declares, wherever it appears in the file, so that a group of related things is one file.
5. As an operator, I want a file that declares the same name twice for the same kind of object to be rejected with a reason, so that a typo cannot silently pick one of them.
6. As an operator, I want a file's declarations to be the same declarations one-line commands and the web interface make, so that there is nothing new to learn.
7. As an operator, I want to submit a file with one command, so that deploying a file is one act.
8. As an operator, I want to submit a file's content through the web interface and the programmatic interface too, so that I can choose whichever is convenient.

### Applying a file

9. As an operator, I want submitting a file to create the objects the cluster does not have yet, so that a new file stands everything up.
10. As an operator, I want submitting a file to replace the objects it declares that the cluster already has, so that changing the file changes the cluster.
11. As an operator, I want a declaration in a file to be complete, so that a field I leave out is not kept from an earlier declaration.
12. As an operator, I want submitting a file to leave everything the file does not name untouched, so that one file cannot damage unrelated **Services**.
13. As an operator, I want removing an object from a file not to remove it from the cluster, so that a file says what should exist rather than what alone exists.
14. As an operator, I want a file to take effect as a whole, so that one rejected object leaves the cluster exactly as it was.
15. As an operator, I want a rejected file to name the object and the reason, so that I know what to fix.
16. As an operator, I want the **Machine** the cluster chose for a **Service** to survive a submission that does not change its placement, so that re-submitting a file does not move running things.
17. As an operator, I want the most recent submission to win regardless of entry point, so that there is a single rule for conflicts.

### Previewing a submission

18. As an operator, I want to preview what a submission would add and change without applying it, so that I see the effect before the cluster changes.
19. As an operator, I want the preview to name the objects, so that I spot a name I did not mean to touch.
20. As an operator, I want the preview to reflect changes made outside the file, so that I notice when the web interface or a one-line command diverged from version control.
21. As an operator, I want the preview to match what a real submission then does, so that I can trust it.

### Removing what a file names

22. As an operator, I want to remove everything a file names with one command, so that taking a file's things down is one act.
23. As an operator, I want a **Volume** removed this way to take its data with it, so that removing is complete.
24. As an operator, I want removing a **Volume** that something outside the file still mounts to be refused with its users named, so that I do not break a **Service** by accident.
25. As an operator, I want names in the file that the cluster no longer has to be ignored, so that removing the same file twice is harmless.
26. As an operator, I want removing a file to be all-or-nothing too, so that a refusal leaves everything in place.
27. As an operator, I want a file's **Services** and **Tasks** removed before the **Volumes** they mount, so that a self-consistent file can be removed as a whole.

### Exporting the Desired state

28. As an operator, I want to export the whole **Desired state** as one file, so that I can bring my files up to date.
29. As an operator, I want the exported file to be the same kind of file I submit, so that submitting it to an empty cluster rebuilds the cluster.
30. As an operator, I want **Secrets** to appear in the export only as references and never as declarations, so that the file is safe to commit and a rebuilt cluster needs its **Secrets** set again.
31. As an operator, I want **Declared Files** exported inline with the **Service** that declares them, so that nothing is lost on the way out.
32. As an operator, I want a **Secret**'s value never to appear in the export, so that committing the export leaks nothing.

### Naming and identity

33. As an operator, I want objects of different kinds to be able to share a name, so that a **Volume** called `data` and a **Service** called `data` do not collide.
34. As an operator, I want nothing in the cluster to record which file an object came from, so that a **Service** declared in a file and one started by a one-line command are the same kind of thing.
35. As an operator, I want to change an object declared in a file through the command line or the web interface, so that a quick fix does not need an edit and a submission.

### Secrets and Tasks in files

36. As an operator, I want a file to reference a **Secret** by name, so that my files are safe to commit and **Secret** values stay apart from them.
37. As an operator, I want a **Task** declared in the same file as the **Services** and **Volumes** it works with, so that a job lives beside what it touches.

### Entry points

38. As an operator, I want the command line, the web interface and the programmatic interface to each submit, remove, preview and export files, so that I never have to switch tools.

## Testing Plans

- **Apply**: a file creates what is new and replaces what it declares; objects the file does not name are untouched.
- **Completeness**: a field dropped from a declaration disappears from the cluster; a **Machine** the cluster chose is not dropped.
- **No removal by apply**: an object removed from a file stays in the cluster and keeps running.
- **Atomicity**: a file with one rejected object changes nothing, and the rejection names the object and the reason.
- **Order**: the same objects written in any order give the same result; a **Service** may mount a **Volume** the file declares after it.
- **Preview**: it names the objects that would be added and changed, and matches what a real submission then does, including differences introduced outside the file.
- **Removal**: a file's **Services**, **Tasks** and **Volumes** go together; a **Volume**'s data goes with it; a **Volume** still mounted from outside the file is refused and nothing is removed; names already gone are ignored.
- **Export round trip**: exporting the **Desired state** and submitting it to an empty cluster reproduces the same **Services**, **Tasks** and **Volumes**; **Secrets** appear only as references and no **Secret** value appears anywhere in the file.
- **Names**: different kinds may share a name; the same kind may not be declared twice in one file.
- **No memory**: after a submission the cluster holds nothing saying which file declared what; a **Service** from a file and one from a one-line command behave alike and can overwrite each other.
- **Entry-point parity**: submitting, removing, previewing and exporting are available through the command line, the web interface and the programmatic interface and give the same result.

## Out of Scope

- Grouping objects under a name, ownership of an object by a file, and anything that scopes a submission to a group.
- `apply` removing objects that are no longer in the file.
- A record of the last submitted content, three-way merge, and partial declarations.
- Exporting **Secret** values.
- **Task** behaviour itself (PRD 0001 stories 62–71); the file format only leaves room for **Tasks**.
- The continuous deployment **Service** (PRD 0005).
- Network isolation between files.
- Change history and rollback of the **Desired state**.
- Building images from source.

## Further Notes

- There is no **Stack**. The word has left `CONTEXT.md`: a declaration file is a batch, not an object the cluster holds. Three alternatives were rejected: a named group with a membership list of its own (a second record of what membership already says, and an empty group means nothing); ownership recorded by source name (buys only per-file export and per-file removal, both of which the file itself already answers); and a k8s-style last-applied record for a three-way merge (the cluster has no second writer of a declaration's fields — the one field it sets, a **Service**'s **Machine**, is not part of a declaration — so comparing the file with the cluster is enough).
- Absorbs PRD 0001 stories 23–30 and the **Stack submission** and **Export round trip** testing plans.
- PRD 0005 still speaks of **Stacks**; its wording is settled when the continuous deployment **Service** is specified.
