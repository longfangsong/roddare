# ADR 0012: nftables in one roddare-owned table replaces iptables

Status: Accepted, 2026-12-21

Terms in **bold** are defined in `CONTEXT.md`. Revises the mechanism of ADR 0006 and ADR 0007; their decisions (per-**Machine** subnets, static routes, DNAT **Machine ports**) stand.

## Context

`infra::network` installed its rules by shelling out to `iptables`, one `-A`/`-I`/`-D` per rule. Four things pushed it over:

1. **The ordering hack.** iptables decides precedence by position in the chain, so excluding peer subnets from MASQUERADE meant "delete our MASQUERADE rule, insert the exclusions at the top, append MASQUERADE again" on every apply — and the rules shared `nat POSTROUTING` with whatever else the host ran.
2. **Check-then-act per rule.** Each rule was `-C` then `-A`. Two concurrent applies duplicate a rule; a failure halfway leaves half a set. Observed on a real **Machine** after re-indexing: five copies of the same `-d 10.2.0.0/24 -j ACCEPT` and a MASQUERADE rule for the subnet the Machine no longer owned.
3. **Two families, two rule sets.** iptables does IPv6 through a second binary (`ip6tables`) and a second copy of every rule, sysctl included. PRD 0002 put IPv6 out of scope, but the next networking change is IPv6, and it would have doubled all of this.
4. **The `iptables` command is a translation layer anyway.** On every current distro it is `iptables-nft`, which parses xtables arguments and emits nftables rules into `table ip nat` / `table ip filter`. The dependency was already nftables; what we kept was the translator.

## Decision

**roddare owns one nftables table, `inet roddare`, and rewrites one chain per concern in a single transaction.**

1. **One table, one owner.** Every rule lives in `table inet roddare`. Nothing outside it is touched, so an operator's own firewall is unaffected and `nft list table inet roddare` is the complete answer to "what did roddare do to my packet path".
2. **One chain per concern**, each written by exactly one function in `infra::network`:
   - `postrouting` (nat, priority 100) — `ensure_nat`: loopback-source masquerade, and the Instance subnet's masquerade with peer subnets excluded *inside the rule* (`ip daddr != { 10.2.0.0/24 }`). Ordering between rules stops mattering.
   - `loopback` (filter, prerouting, priority -300) — `ensure_nat`: drops what an **Instance** sends to the **Machine**'s `127.0.0.0/8` (ADR 0007).
   - `input` (filter, priority 0) — `ensure_dns_reachable`: Instances may query the DNS responder.
   - `prerouting` + `output` (nat, priority -100) — `apply_machine_ports`: the DNAT rules for every **Machine port** on the Machine, as a whole set.
3. **Whole-chain replacement in one `nft -f -` transaction.** Each chain is `flush`ed and re-populated from the desired set in a single script, so re-applying is a no-op with no duplicate and no stale rule, and a failure lands nothing at all. The Keeper only writes when the set it wants differs from the set it last applied, or when its rules are gone. To notice the latter it lists its own table once per reconcile pass; a steady cluster runs no other `nft`.
4. **IPv4 rules in an `inet` table.** Rules match `ip saddr`/`ip daddr`, and the family-agnostic port matches carry `meta nfproto ipv4`. IPv6 later becomes more rules in the same chains rather than a parallel `ip6tables` code path.
5. **`inet` means `accept` no longer outranks another table.** A host firewall with a DROP policy in its own table still drops what we accept: an `accept` verdict ends roddare's chain, not the hook. `ensure_dns_reachable` therefore only guarantees roddare never drops the query itself. (It was already true for nft-native firewalls; it is now true for iptables-nft ones too.)
6. **Still shelling out.** `nft -f -` instead of `iptables`: no netlink crate, no new daemon, and the ruleset is reproducible by hand from the log line on failure (the script is quoted back).

## Consequences

- **Zero new concepts, one new package.** `nftables` replaces `iptables` in `scripts/install.sh` and the README; `nft` ships with every distro we support.
- **Host state is still host state.** A reboot or a `nft flush ruleset` loses the rules; the Keeper re-adds them on the next reconcile pass. It looks at whether its chains hold rules, not at which: Keepers sharing one host write the same chains, and comparing content would have each undo the other forever. A single rule deleted by hand therefore stays gone until the set changes.
- **Re-indexing a Machine now cleans up after itself.** Rebuilding a chain from the desired set removes rules for subnets the Machine no longer owns — the leftovers above came from the per-rule `-D` approach.
- **An upgraded Machine cleans up after itself.** Rules installed by the iptables version live in `table ip nat` / `table ip filter` and would be DNATed a second time. On start the Keeper deletes the rules v0.0.3 wrote (its `roddare-*`-tagged DNAT rules, masquerade, peer ACCEPT and DNS rules), leaving any other iptables rules on the host alone. The cleanup is best-effort and idempotent, so a fresh Machine without `iptables` is unaffected.
- **A host firewall can still shadow a **Machine port**.** If the operator DNATs the same port in their own table, both rules run at priority -100 in unspecified order. Documented, not solved.
- Revisit if a per-connection policy is ever needed (e.g. rate limiting per **Service**), which would want its own chain rather than more rules in `prerouting`.
