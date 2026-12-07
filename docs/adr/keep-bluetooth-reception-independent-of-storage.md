---
date: 2026-12-07
---

# Keep Bluetooth reception independent of storage latency

## Status

Proposed.
Once accepted, it replaces the per-reception durability in the [redb decision](store-meter-history-in-redb.md).

## Context

Collection stopped during storage stalls until a restart.
The scan committed each reading durably inside its signal loop.
A full signal queue stops zbus from reading replies, so the health check waited forever.
[zbus `Connection`](https://docs.rs/zbus/6.5.0/zbus/connection/struct.Connection.html)

## Decision

The scan runs on the single runtime worker and hands the newest reading and its reception time to the main thread, which stores it.
A health check still unanswered at the next check ends the scan.
Readings commit durably only with a new minute sample, a notification state change, or expiry.
[redb `Durability`](https://docs.rs/redb/5.0.0/redb/enum.Durability.html)

## Alternatives

A health check deadline alone would reconnect after each stall and lose its readings.
Blocking storage threads would exceed the two-thread receiver footprint.

## Consequences

A crash can roll the last reception back up to a minute, so a loss notice can come early.
A stall delays confirmation by its length.
Reconsider if stalls approach the loss threshold.

## Confirmation

Tests stall the store, leave a health check unanswered, and count synchronizations within a minute.
On the device, collection survives a storage stress run with a lower write rate.
