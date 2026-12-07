---
date: 2026-12-07
---

# Keep Bluetooth reception independent of storage latency

## Status

Proposed.
Once accepted, it replaces per-reception durability in the [redb decision](store-meter-history-in-redb.md).

## Context

The scan committed each reading durably inside its signal loop, so a storage stall filled the zbus queue and blocked the health check reply forever.
[zbus `Connection`](https://docs.rs/zbus/6.5.0/zbus/connection/struct.Connection.html)

## Decision

The scan runs on the runtime worker and queues stamped readings for the main thread, which stores them in order.
The queue holds one loss interval at one reading per second, three times the observed rate.
While full, it drops newer readings and logs their count.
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

Tests stall the store, overflow the queue, deliver a late reading in both orders, and count synchronizations.
On the device, collection survives a storage stress run with fewer writes.
