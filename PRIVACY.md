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

When `backend_collector` is enabled, the MCP reader creates `chat-history.sqlite3` beside the configured state database. On the first read it scans only the room IDs listed in `backend_collector.room_ids`, in bounded pages, and stores their locally available message rows. Later reads add new rows and query this cache. The cache stores message text without encryption and has no automatic retention limit. A long-message body is cached after an explicit `kakao_read_long_message` call succeeds.

For database-backed rooms, the history cache also stores attachment kind, display name, and count so each `[사진]` or `[동영상]` message can be linked by `log_id`. It does not store signed KakaoTalk download URLs. `kakao_save_attachment` downloads only the selected item when explicitly called, with a 256 MiB per-file limit, and saves it without encryption under `state/media/`. `kakao_read_room` then returns the local path and `file_uri` beside that message. Media is not downloaded during the initial history scan and has no automatic retention limit.

The Rust backend watcher can also keep the text of new messages for rooms listed in `backend_collector.handoff_room_ids`, so that another program on the same computer can read them. This is off by default. The text is stored unencrypted and is deleted after `handoff_retention_minutes` (seven days by default) while the watcher runs.

For rooms that are also listed in `backend_collector.attachment_text_room_ids`, the watcher finds the text in new photos and files (PDF, Word, Excel, PowerPoint, HWP, HWPX, plain text, and photos through the text recognition that comes with Windows). The file is downloaded into memory, read by a helper process on the same computer and dropped. It is never written to disk. Only the text is kept, in the same way and for the same time as message text. Until a file has been read, its name and download address are stored too. This is off by default.

The project does not persist raw database keys or plaintext copies of KakaoTalk database files. The optional history cache is a local transcript archive for the explicitly selected rooms.

## Data exposed through MCP

- Room titles are replaced with user-chosen opaque IDs.
- Approved source aliases are opt-in and should contain only information the user intends to expose to the scheduling owner.
- Health responses are content-free.
- Message text is returned only by explicit allowlisted read/candidate operations.

## Network behavior

Network access is off by default. With `attachment_text_room_ids`, the watcher downloads new photos and files of those rooms over HTTPS from KakaoTalk's own file servers (`talk.kakaocdn.net` and `dn.talk.kakao.com`) and from nowhere else. An explicit `kakao_save_attachment` call fetches a selected media file from the same approved KakaoTalk file servers. An explicit long-message read makes a GET request to the KakaoTalk media URL derived from that message's local database path (`dn-m.talk.kakao.com`) and stores a successful text response in the local history cache. The optional webhook accepts only loopback destinations and requires an environment-provided signing secret. Calendar integration is a separate optional component with its own credential and authorization boundary.

## Deletion

Stop the watcher and MCP server, then delete `state/` to remove bridge state, the transcript cache, and saved media. Delete `config.json` and its backups to remove room titles and local policy. Uninstalling the Python package alone does not delete those files.

## Public bug reports

Never attach production configuration, state databases, logs containing message text, screenshots of conversations, or Scheduled Task XML. Use synthetic fixtures and redact local paths.
