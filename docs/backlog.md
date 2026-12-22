# Backlog

Ideas and known gaps recorded during design discussions, not yet scheduled.

## IPv6-only clusters

Today a **Machine** must have an IPv4 **LAN address**; a **Machine** without IPv6 degrades to IPv4-only, but one without IPv4 cannot join. Supporting a cluster whose Machines have only IPv6 LAN addresses (instances get IPv6-only addresses, DNS returns no A records, Coordinator and Machine ports work over IPv6 only) is future work.

## LAN address drift and Coordinator address discovery

Handling a **Machine**'s LAN address changing while it runs (DHCP or IPv6 prefix renumbering): periodic re-detection of LAN addresses, re-binding the **Coordinator**'s external listener when its own LAN address changes, and a way for **Keepers** to discover a **Coordinator** whose configured address stopped working (including when the **Coordinator** moves to another **Machine**). Deferred.
