# Traffic Studio — Roadmap

> **Định hướng cốt lõi:** Local-first HTTP(S) capture, analysis & API testing app trên Desktop (Windows trước, mở rộng macOS/Linux sau) và Mobile Companion. Đầy đủ toàn bộ tính năng tương đương Reqable Community + Premium ở chế độ **offline / không giới hạn rule / không Cloud lock-in**, bổ sung Tracker, Analytics drill-down và đồng bộ qua Git/File cục bộ.

---

## Hiện trạng (Foundation đã có)

Dựa trên [CHANGELOG.md](CHANGELOG.md) và [docs/FEATURE_INVENTORY.md](docs/FEATURE_INVENTORY.md):

- **Shell & UI:** Tauri 2 (Rust) + React 19 / TypeScript / Vite / Tailwind, dark/light theme, VI/EN, multi-pane workbench (1–4 panes), detached windows, Reqable-style empty state & `NativeTrafficView`.
- **Capture & Protocol:** Adapter `mitmproxy` xác thực cục bộ (regular / reverse / upstream, TLS interception, breakpoint, rewrite, mock, gateway, mirror, WebSocket/SSE, HTTP/3 reverse fixture), Packet capture tool, HAR 1.2 & Charles XML import/export.
- **API Client:** Native HTTP client (multipart, Digest/OAuth, QuickJS pre/post scripts, cookie jars), Collection/Environment/History gắn trực tiếp với Capture.
- **Storage & Search:** SQLite metadata + streaming body store, FTS5 `flow_search` (đã benchmark 100k rows), DPAPI secret vault, backup/restore checksum, body retention GC.
- **Cải tiến riêng & Mobile Bridge:** Tracker (table / Kanban / timeline), Analytics, LAN ingest (`POST /v1/ingest` + QR pairing cho `traffic-studio-mobile`), local MCP server.
- **Packaging:** Đã build được MSI cục bộ (`Traffic Studio_0.1.0_x64_en-US.msi`, ~7 MB, unsigned).

---

## Phase 1 — Ổn định Core & Nghiệm thu Native Release (0.1.x)

Mục tiêu: Đưa bản desktop Windows từ trạng thái dev/pre-release thành bản cài đặt dùng làm **app chính hàng ngày**.

- [ ] **Hoàn thiện Capture Engine & Parity Audit:**
  - [ ] Rà soát và nghiệm thu tương tác native toàn bộ checklist trong [docs/FEATURE_INVENTORY.md](docs/FEATURE_INVENTORY.md).
  - [ ] Kiểm thử 100k-flow soak test (memory leak, tốc độ scroll/virtual list, FTS5 query latency, GC body retention).
  - [ ] Xác minh các luồng Breakpoint, Rewrite, Mock, Gateway, Mirror, Throttle chạy ổn định với traffic thực tế (HTTP/1.1, HTTP/2, WebSocket, SSE).
- [ ] **Installer & Distribution (Windows):**
  - [ ] Bổ sung NSIS installer song song với MSI.
  - [ ] Test clean-machine install / upgrade / uninstall (kèm cài/gỡ Root CA sạch sẽ).
  - [ ] Code signing (hoặc quy trình release có checksum/SHA256 rõ ràng cho bản open-source).

---

## Phase 2 — Full "Pro" Parity (Local-First, Không Giới Hạn)

Mục tiêu: Mở khóa toàn bộ trải nghiệm tương đương bản Premium của debugging proxy thương mại nhưng chạy 100% cục bộ, **không cần tài khoản, không Cloud**.

- [ ] **Unlimited Rules & Inspection:**
  - [ ] Không giới hạn số lượng rule cho Rewrite, Breakpoint, Scripting, Gateway, Mirror, Secondary/Reverse Proxy.
  - [ ] Không giới hạn số điều kiện Search / Auto-highlight, Bookmark folders, Diff pool (so sánh nhiều request/session), nhiều Windows / Sessions song song.
  - [ ] Không giới hạn lịch sử Traffic & API History (quản lý theo retention quota do người dùng cấu hình).
- [ ] **Scripting & Decoders nâng cao:**
  - [ ] Hoàn thiện Python/JS scripting console với log real-time và template mẫu (sửa header, giải mã body, auto-sign request).
  - [ ] Mở rộng body decoders (Protobuf wire/schema, AES-GCM lab, hex, image, media, SSE/WS frame inspector).
- [ ] **Local MCP Server (Full Read/Write):**
  - [ ] Mở toàn bộ MCP tools (read + write) cho AI coding agents (Cursor, Claude, Antigravity...) để đọc traffic, tạo mock/rewrite rule, sinh API request hoặc test script trực tiếp trên workspace local.

---

## Phase 3 — Git-Native Sync (Thay thế hoàn toàn Cloud)

Mục tiêu: Đồng bộ đa thiết bị và làm việc nhóm không cần server trung gian hay gói trả phí.

- [ ] **Workspace dạng File/Folder chuẩn hóa (JSON/YAML):**
  - [ ] Export/Sync Collections, Environments, Rewrite/Mock Rules, Scripts và Saved Queries ra cấu trúc thư mục sạch sẽ, dễ đọc diff trên Git.
  - [ ] Tách biệt tuyệt đối **Secrets / Tokens / Passwords** (lưu trong OS Keychain / DPAPI vault, tự động loại khỏi file commit).
- [ ] **Git Workflow tích hợp:**
  - [ ] Hỗ trợ `git pull` / `git push` / conflict handling cơ bản ngay trong app hoặc qua CLI cho người dùng thích sync giữa nhiều máy cá nhân / team nhỏ.

---

## Phase 4 — Mobile Companion & Đa Nền Tảng

- [ ] **Traffic Studio Mobile (`traffic-studio-mobile`):**
  - [ ] Hoàn thiện VPN local capture trên Android/iOS, quét QR pairing từ Desktop qua `POST /v1/ingest`.
  - [ ] Hỗ trợ chọn app cụ thể trên Android để capture, tự động hướng dẫn cài CA cert và đẩy flow về Desktop theo thời gian thực.
- [ ] **Cross-Platform Desktop:**
  - [ ] Mở rộng build & test cho **macOS** (Apple Silicon + Intel, Keychain, system proxy) và **Linux** (AppImage/deb, Secret Service).

---

## Nguyên tắc phát triển

1. **Không Cloud Lock-in, Không Telemetry:** Mọi dữ liệu nằm trên máy người dùng; đồng bộ qua LAN hoặc Git.
2. **Sạch bản quyền (Clean-room):** Tham khảo workflow/UX từ các debugging proxy hiện đại nhưng tự thiết kế và triển khai độc lập trên nền tảng open-source (`mitmproxy`, `Tauri`, `SQLite`, `QuickJS`).
3. **Không biến thành IDE cồng kềnh:** Giữ đúng trọng tâm *Capture $\leftrightarrow$ Inspect $\leftrightarrow$ Replay/Test $\leftrightarrow$ Track*, chỉ expose MCP khi người dùng bật.
