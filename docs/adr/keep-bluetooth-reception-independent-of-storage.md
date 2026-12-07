---
date: 2026-12-07
---

# Keep Bluetooth reception independent of storage latency

## Status

Proposed.
Once accepted, it replaces per-reception durability in the [redb decision](store-meter-history-in-redb.md).

## Context

The scan committed each reading durably in its signal loop, so storage stalls filled the zbus queue and blocked health checks.
[zbus `Connection`](https://docs.rs/zbus/6.5.0/zbus/connection/struct.Connection.html)

## Decision

The scan runs on the runtime worker and queues stamped readings for the main thread to store in order.
The queue holds one reading per second of the loss interval, triple the observed rate.
When full, it drops and counts newer readings.
Loss checks wait until storage empties the queue.
An unanswered health check ends the scan at the next check.
Only minute samples, notification state changes, and expiry commit durably.
A stored loss time keeps earlier readings from ending a loss.
[redb `Durability`](https://docs.rs/redb/5.0.0/redb/enum.Durability.html)

## Alternatives

Keeping only the newest reading can skip a confirmation.
Blocking threads would exceed the two-thread footprint.

## Consequences

A crash can roll the last reception back up to a minute.
Reconsider if stalls outlast the queue, which then loses readings.

## Confirmation

Tests stall the store, overflow the queue, check loss between writes, order late readings, and count synchronizations.
On the device, collection survives a storage stress run with fewer writes.
