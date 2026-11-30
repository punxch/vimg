# ADR-0008: Release obsolete Yazi preview interest

Date: 2026-10-13
Status: Accepted

## Context

The latest-preview queue prioritizes the newest job but still generates old
queued previews after it completes. DDS has no per-request socket disconnect,
so the service cannot infer when an individual preview is abandoned. This
wastes CPU during rapid browsing and can leave the next preview waiting behind
an obsolete job that has just started.

## Decision

An interactive request opts in with `latest: true`, keyed by its DDS sender.
Each sender has one current preview interest. Replacing that interest removes
the sender from the previous job; if no interactive or batch requester remains,
an unstarted job is removed. An already queued shared preview is moved to the
newest position when selected again.

The plugin also sends `vimg-gridthumb-cancel` with its previous cache on hover
or tab changes. This covers navigation to a cached preview, non-video file or
empty directory. Cancellation must match both DDS sender and current cache.
The synchronous publication seam checks the current hovered file so a late
asynchronous preload cannot requeue an abandoned preview.

Ready notifications force a peek of the currently hovered source without
resetting its preview position. Yazi otherwise reuses the unchanged source's
existing preview and does not display the newly published animated cache.

Keep legacy/batch subscriptions separate from interactive interest, including
anonymous batch requests. A shared job survives while any requester remains.
A running job cancels cooperatively once its last requester leaves. It keeps
its cache reservation and admission slot through cleanup. Renewed interest in
the same cache schedules one successor. Once publication begins, the writer
completes the AVIF and manifest together with respect to cancellation.

In a Windows service with one worker, a libav preview that has submitted all
grids to its in-process SVT encoder can transfer the encoder thread and its
temporary AVIF to a cleanup thread. A withdrawal wakes the worker even if it
is already waiting for encoder exit. The cleanup thread joins the encoder and
removes the temporary file before releasing the key. While that cleanup is in
progress, a different preview can start its first physical libav window. The
remaining windows and encoder allocation wait for cleanup, including encoder
allocation for a one-window clip. Withdrawing the new preview wakes that wait
and stops its first decoder. Other backends wait before starting their attempt.
Earlier cancellations and services with multiple workers finish cleanup on
their worker.

The temporary AVIF stays covered until publication wins, including withdrawals
after encoder exit. Cleanup retries Windows sharing and lock violations. Any
other deletion error wakes the waiting preview with a failure. Reselections of
the old key and other requests that need rendering receive failed deliveries
while the temporary path remains. The old key still takes one admission slot.
A valid cached preview for another key can be delivered. Once the service
confirms the temporary path has disappeared, new requests can render again.

## Consequences

The service performs less unnecessary work after rapid navigation, without
changing the ten-job admission limit or the configurable executing-job limit.
A waiting preview can start when the obsolete job reaches a checkpoint and
releases its resources. Clients that omit `latest` keep the existing behavior. Abrupt client termination is not
detected by this protocol; no inactivity timeout is inferred from silence.

Regression tests exercise the DDS parsing and scheduler seam, mixed interactive
and batch requests, shared jobs, cancellation and stale asynchronous plugin
completion. The performance report compares real Yazi DDS requests and ready
callbacks using identical native rendering and byte-identical AVIF output.
