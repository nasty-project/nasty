# Replication: NASty to NASty

Design for replicating subvolumes from one NASty box to another, so a second
appliance holds a browsable, snapshot-versioned copy that can be promoted if
the first one is lost.

NASty already ships backup profiles (rustic, see `docs/backup-restore.md`).
Backups answer "get my files back"; they land in a repository that only
rustic can read, and restoring a large subvolume means a full restore before
anything can use it. Replication answers "a second box can take over": the
copy is a real subvolume, with the same snapshot history, that can be
shared, cloned or promoted in place.

ZFS users get this from `zfs send | zfs recv`. bcachefs has no equivalent
today (an RFC for subvolume send/recv is open upstream as
koverstreet/bcachefs-tools#1245, and upstream is not reviewing PRs until its
Rust rewrite lands). This design delivers replication **now**, on the
primitives bcachefs and NASty already have, and keeps the transfer step
behind a seam so a future `bcachefs send` can replace it without changing
anything an operator sees.

## Scope

**In scope (v1):**
- Replicate a **filesystem** subvolume from a *source* box to a *target*
  box on a cron schedule, from a read-only snapshot, never from live data.
- The target keeps a snapshot per successful run, named identically to the
  source snapshot, with its own retention.
- **The target pulls.** The source grants the target read-only access to
  its snapshots; it never holds credentials for the target.
- Peer pairing between two boxes from the WebUI.
- Promote: end a replication relationship and make the replica writable.
- Replica subvolumes are visible as dependents of their task, so they
  cannot be deleted out from under it.

**Out of scope (explicitly deferred):**
- Block subvolumes (phase 2, see *Follow-ups*).
- Push mode (source writes to target).
- Continuous or near-real-time replication. Every run walks the tree; this
  is for hourly-or-slower schedules.
- Consistency groups (several subvolumes snapshotted at one instant).
- Fan-out or chained replication (A -> B -> C).
- Automatic failback / reverse replication after a promote.

## Why the target pulls

A replica's main job is to survive the loss or compromise of the source.
If the source pushes, the source must hold a credential that can write to
the target, and an attacker on the source can use it to delete the
target's snapshots along with the original data.

With pull, the source hands the target a key that can only *read* its
snapshots. Nothing on the source can modify or delete anything on the
target. This is the same property `rest-server --append-only` gives restic
users, and it comes for free from the direction of the connection.

The cost is that the target must be able to reach the source (SSH, port 22
or configured). For an offsite target that usually means a VPN, which
operators replicating offsite already run.

## Encryption

The target must be trusted. v1 has no equivalent of a ZFS raw send.

- rsync reads the snapshot from the mounted, unlocked source filesystem,
  so the data crosses SSH and arrives on the target as plaintext.
- At rest on the target it is protected only by the target's own
  filesystem. A replica of encrypted data belongs on an encrypted target
  filesystem with its own key, which can also be sealed to the target's
  TPM2. The pairing wizard warns when the source filesystem is encrypted
  and the target's is not.
- That is the nature of a replica: to take over, the target has to read
  the data. With ZFS raw sends too, the key is loaded on the target before
  a failover.

A copy on a host that is not trusted is a job for backups. rustic
encrypts before anything leaves the box, so the repository host never
sees plaintext.

A raw mode would need bcachefs itself to send encrypted extents as they
are. NASty encrypts per filesystem, not per subvolume, and the send/recv
RFC (koverstreet/bcachefs-tools#1245) is a logical stream, not raw
extents. It is listed under follow-ups as a possible later transport.

## Architecture

### One replication run

1. **Target** asks the **source** (engine RPC over HTTPS, peer token) to
   create a read-only snapshot `repl-<task_id>-<UTC timestamp>` of the
   source subvolume, using the existing `snapshot.create`.
2. **Target** pulls the snapshot's contents with rsync over SSH from
   `{mount}/{subvol}@{snap}/` into its **replica subvolume**. The replica
   is dedicated to the task; the sync mirrors the source exactly, deletes
   included, but only inside the replica.
3. **Only if rsync exits 0**, the target snapshots the replica with the
   same name (`{subvol}@repl-<task_id>-<ts>` on the target).
4. Both sides apply their own retention: the source keeps the most recent
   `source_keep` replication snapshots (at least 1, the base for the next
   run's comparison), and the target applies a `RetentionPolicy` (reused
   from backup profiles).

A failed or interrupted run leaves the replica's working tree partially
updated but **every previous snapshot untouched**. The next run converges
it. Operators restore or promote from a snapshot, never from the working
tree, while a run is in progress.

### Transport seam

Step 2 is the only step that moves data, and it sits behind a trait:

```rust
#[async_trait]
trait ReplicationTransport {
    /// Bring `replica_path` to the exact contents of the source snapshot.
    /// `base` is the previous snapshot both sides hold, if any.
    async fn sync(&self, ctx: &RunCtx, snap: &SnapRef, base: Option<&SnapRef>)
        -> Result<TransferStats, ReplError>;
}
```

v1 ships `RsyncTransport`. A future `BcachefsSendTransport` would use
`base` to send only the keys that changed between snapshots, turning a
full-tree walk into a true incremental. Task configuration, scheduling,
retention, promotion and the WebUI do not change when it lands.

### rsync invocation

```
rsync -aHAX --numeric-ids --delete --inplace --partial \
      --filter='-x user.nasty.*' --filter='-x bcachefs.*' \
      -e 'ssh -i <task key> -o UserKnownHostsFile=<pinned> -o StrictHostKeyChecking=yes' \
      <source>:<subvol>@<snap>/ /fs/<target fs>/<replica>/
```

- `--numeric-ids`: replicas must keep uid/gid exactly; the target may not
  have the same users.
- **`--filter='-x user.nasty.*'`**: NASty stores subvolume metadata
  (`user.nasty.type`, `comment`, `volsize`, …) as xattrs on the subvolume
  root. Without this filter the source's metadata would overwrite the
  replica's on every run.
- `--filter='-x bcachefs.*'`: per-inode bcachefs options are a property of
  the target's filesystem configuration, not of the data.
- `--delete` is safe because the destination is always the task's own
  replica subvolume, resolved by the engine and validated to be the task's
  registered replica path before rsync starts (never a path from the RPC
  request).
- Invoked through `nasty_common::cmd`, per CONTRIBUTING.md. rsync exit
  codes are mapped explicitly: 0 = success, 24 (vanished files) cannot
  happen from a snapshot and is treated as failure, everything else
  failure with stderr kept in the run result.

### Source-side access: the read-only key

Pairing installs a per-task public key on the source with a forced
command:

```
restrict,command="rrsync -ro /fs/<fs>" ssh-ed25519 AAAA… nasty-repl:<task_id>
```

- `rrsync -ro` allows only rsync reads, under one filesystem root. No
  shell, no port forwarding, no writes. **It is not on the NASty image
  today** (the rsync package installs only `rsync` and `rsync-ssl`); this
  work adds nixpkgs' `rrsync` to the system packages.
- One key per task: revoking a task revokes exactly its access.
- The key line is managed by the engine, reusing the code behind
  `system.ssh.add_key` / `system.ssh.remove_key` (which already manage
  `/root/.ssh/authorized_keys`); the `nasty-repl:` comment marks
  engine-owned lines so the existing key UI shows them as managed and
  refuses to remove them by hand while their task exists.
- Security note (stated in the WebUI on pairing): a target can read every
  subvolume on that source filesystem, not just the replicated one. A
  per-subvolume root is not possible because snapshots of a subvolume sit
  beside it (`{subvol}@{snap}`), not inside it.

### Peers and pairing

A **peer** is another NASty box this one replicates with.

1. On the **source**, the operator creates a one-time pairing code
   (`replication.peer.pairing_code`): a short-lived API token scoped to
   `replication.peer.accept` only.
2. On the **target**, the operator enters the source's address and the
   code (`replication.peer.pair`). The target:
   - calls the source's `replication.peer.accept` over HTTPS with the code,
     sending its engine id and hostname;
   - receives a long-lived **peer token** scoped to the replication methods
     the target needs on the source (snapshot create/list/delete for
     `repl-*` names on subvolumes with a task, and key management for its
     own task keys);
   - records the source's SSH host key from `ssh-keyscan`, shown to the
     operator for confirmation, then pinned.
3. Peer tokens and private keys are stored encrypted with systemd-creds,
   exactly as backup profile secrets are.

TLS: the target trusts the source's Caddy certificate the same way backup
profiles trust a REST target (`ca_cert` PEM per peer).

### State

`/var/lib/nasty/replication/peers/<peer_id>.json` and
`/var/lib/nasty/replication/tasks/<task_id>.json`, written through the same
`state_dir().save()` pattern as NVMe-oF subsystems and backup profiles.

```rust
struct ReplicationTask {
    id: String,
    name: String,
    enabled: bool,
    peer_id: String,              // the source
    source_filesystem: String,
    source_subvolume: String,
    target_filesystem: String,
    replica_subvolume: String,    // created by task.create, owned by the task
    schedule: String,             // cron, same parser as backup schedules
    source_keep: u32,             // >= 1
    retention: RetentionPolicy,
    last_run: Option<ReplicationRunResult>,
    state: TaskState,             // Active | Paused | Promoted
}
```

### Promote

`replication.task.promote { id, confirm_name }` on the target:

- refuses while a run is in progress;
- by default rolls the replica back to the **latest replication snapshot**
  (the working tree may hold a partial run) using the existing
  `snapshot.rollback`;
- removes the task's key from the source if the source is reachable
  (best effort, logged either way);
- marks the task `Promoted`. The replica is now an ordinary writable
  subvolume; its snapshots stay.

## Engine surface

New crate `nasty-replication`, depending on `nasty-backup` for the cron
scheduler, job runner and `RetentionPolicy` rather than duplicating them.

- `ReplicationService`: tasks, peers, run orchestration.
- `RsyncTransport`: the v1 transport.
- Scheduler: registered on the existing 60 s scheduler tick.
- Jobs: runs are long-lived jobs (`backup.jobs.*` shape), with progress
  from `rsync --info=progress2` parsed to bytes/files.
- Dependents: `subvolume_dependents.rs` and `fs_dependents.rs` gain
  `replication_tasks: Vec<String>`. A subvolume that is a task's source or
  replica cannot be deleted until the task is deleted or promoted.

## RPC / registry

| Method | Role | Box |
|---|---|---|
| `replication.peer.list` / `get` | any | both |
| `replication.peer.pairing_code` | admin | source |
| `replication.peer.accept` | pairing code only | source |
| `replication.peer.pair` | admin | target |
| `replication.peer.delete` | admin | both |
| `replication.task.list` / `get` / `status` | any | target |
| `replication.task.create` / `update` / `delete` | admin | target |
| `replication.task.run` | operator | target |
| `replication.task.promote` | admin | target |
| `replication.source.snapshot` / `prune` / `key.*` | peer token only | source |

`replication.source.*` are the only methods a peer token can call, and they
refuse any snapshot whose name does not start with `repl-<task_id>-` for a
task registered by that peer.

## WebUI

- **Replication** page beside Backups: peers, tasks, last run, next run,
  bytes moved, a per-task history.
- Pairing wizard (target side) with host-key confirmation.
- Task create: pick peer, source subvolume (listed live from the peer),
  target filesystem, replica name, schedule, retention.
- Subvolume pages show a "Replicated to/from" badge and link to the task.
- Promote behind a typed-name confirmation, with the rollback-to-last-
  snapshot default explained.

## Error handling

- A run that fails anywhere leaves no new snapshot on the target and the
  source snapshot is kept (it will be the base for the retry). The error
  and rsync stderr tail are stored in `last_run` and raised as an alert
  after N consecutive failures (alert thresholds as in
  `docs/alert-thresholds.md`).
- Overlapping runs of one task are refused, not queued.
- Peer unreachable: the run fails fast, without touching the replica.
- Clock skew between boxes cannot reorder snapshots: names use the
  source's timestamp, and order is taken from the source snapshot list.

## Testing

- Unit: task state machine, retention selection, rsync exit-code mapping,
  snapshot-name validation for peer-token calls, dependents.
- Integration (two engines on one box, two loop-backed bcachefs
  filesystems, SSH to localhost): first run, incremental run, deletions
  propagate, failed run leaves snapshots intact, promote rolls back the
  working tree, `user.nasty.*` xattrs on the replica survive a run.
- Security: a peer token cannot create or delete non-`repl-` snapshots or
  touch another task's snapshots; the task key cannot write on the source.

## Follow-ups (explicitly not v1)

- **Block subvolumes.** No changed-block information exists, so v1 would
  have to reread the whole image each run. Plan: `rsync --inplace
  --no-whole-file` of the snapshot's `vol.img` first, then a chunked-hash
  transport that sends only differing blocks.
- **`BcachefsSendTransport`**, when bcachefs has send/recv.
- **Raw (still-encrypted) transfer** to a target that never holds the
  key, if bcachefs ever sends encrypted extents as they are. Promoting
  such a replica would still mean loading the source's key on the target.
- Push mode for sources that cannot be reached by the target.
- Consistency groups.
- Bandwidth limit per task (`rsync --bwlimit`) and a WireGuard helper for
  offsite peers.
