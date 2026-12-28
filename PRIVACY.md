# Privacy and data boundaries

KakaoTalk Local MCP is designed to run locally under the same Windows user who owns the KakaoTalk session. It has no hosted service and includes no telemetry.

## Data processed locally

Depending on enabled features, the bridge may temporarily process:

- exact titles for explicitly configured rooms;
- a bounded recent transcript used for readback or event detection;
- opaque room IDs and message fingerprints;
- bounded schedule-candidate context;
- encrypted KakaoTalk database pages and keys held only in process memory by the optional backend reader.

## Data persisted locally

The state database stores operational cursors, fingerprints, bounded events, candidate state, and idempotency records. Retention is configurable. Do not sync this state directory to cloud storage.

The Rust backend watcher can also keep the text of new messages for rooms listed in `backend_collector.handoff_room_ids`, so that another program on the same computer can read them. This is off by default. The text is stored unencrypted and is deleted after `handoff_retention_minutes` (seven days by default) while the watcher runs.

For rooms that are also listed in `backend_collector.attachment_text_room_ids`, the watcher finds the text in new photos and files (PDF, Word, Excel, PowerPoint, HWP, HWPX, plain text, and photos through the text recognition that comes with Windows). The file is downloaded into memory, read by a helper process on the same computer and dropped. It is never written to disk. Only the text is kept, in the same way and for the same time as message text. Until a file has been read, its name and download address are stored too. This is off by default.

The project does not intentionally persist raw database keys, plaintext KakaoTalk databases, or a full transcript archive.

## Data exposed through MCP

- Room titles are replaced with user-chosen opaque IDs.
- Approved source aliases are opt-in and should contain only information the user intends to expose to the scheduling owner.
- Health responses are content-free.
- Message text is returned only by explicit allowlisted read/candidate operations.

## Network behavior

Network access is off by default. With `attachment_text_room_ids`, the watcher downloads new photos and files of those rooms over HTTPS from KakaoTalk's own file servers (`talk.kakaocdn.net` and `dn.talk.kakao.com`) and from nowhere else. It sends nothing but the address that came with the message. The optional webhook accepts only loopback destinations and requires an environment-provided signing secret. Calendar integration is a separate optional component with its own credential and authorization boundary.

## Deletion

Stop the watcher, then delete the local `state/` directory to remove bridge state. Delete `config.json` and its backups to remove room titles and local policy. Uninstalling the Python package alone does not delete those files.

## Public bug reports

Never attach production configuration, state databases, logs containing message text, screenshots of conversations, or Scheduled Task XML. Use synthetic fixtures and redact local paths.
