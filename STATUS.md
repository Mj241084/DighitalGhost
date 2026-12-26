# DigitalGhost — Phase 1 Status

آخرین به‌روزرسانی: ۲۶ دسامبر ۲۰۲۶
منبع حقیقت: `DigitalGhost — سند معماری.md` (نسخه ۱.۱)

## خلاصه

پیشرفت فاز ۱ (هستهٔ headless): **۱۰۰٪** (پیاده‌سازی + تست‌های پذیرش ۱–۱۸). تنها کار وابسته به سرویس زنده، اجرای `dg-cli probe` با کلید واقعی برای TBVهای 7، 8، 9، 11، 12، 30 و 31 است.

| بخش | وضعیت | تعداد تست (سبز) |
| --- | --- | --- |
| `dg-types` | کامل | 5 |
| `dg-store` | کامل | 13 (4 lib + 1 compaction_chain + 5 gc + 1 recovery + 2 schema) |
| `dg-bus` | کامل | 6 |
| `dg-permissions` | کامل | 27 (25 lib + 2 matrix) |
| `dg-syntax` | کامل | 4 |
| `dg-tools` | کامل | 29 (20 lib + 1 git_hardening + 3 permissions + 5 write_protocol) |
| `dg-providers` | کامل | 47 (22 lib + 14 adapters + 8 executor + 3 http_server) |
| `dg-agents` | کامل | 14 (7 lib + 7 agent_loop) |
| `dg-core` | کامل | 39 (19 lib + 20 acceptance) |
| `dg-cli` | کامل | 0 (smoke-tested via `--mock` & `--version`) |
| `dg-mcp` / `dg-skills` / `dg-telegram` | stub فازهای بعد | 0 |
| **جمع کل** | **همه سبز** | **184 passed, 0 failed** |

## گیت‌های کیفیت (اجرا شده و سبز)

- `cargo fmt --all -- --check` → پاک
- `cargo clippy --workspace --all-targets -- -D warnings` → **سبز** (فقط هشدارهای manifest برای وابستگی‌های فازهای بعد)
- `cargo clippy -p dg-core --all-targets --features testing -- -D warnings` → **سبز**
- `cargo clippy -p dg-tools --all-targets --features testing -- -D warnings` → **سبز**
- `cargo test --workspace` → **184 سبز، 0 ناموفق** (به دلیل feature unification در `dg-cli`، تست‌های پذیرش و `write_protocol` هم اجرا می‌شوند)

## جدول پذیرش §21 (۱ تا ۱۸)

| # | عنوان | نام تست / فایل |
| --- | --- | --- |
| 1 | حلقهٔ read → edit → test | `dg-core/tests/acceptance.rs::t01_read_edit_test_loop` |
| 2 | گارد خواندن-قبل-از-نوشتن و تغییر بیرونی | `dg-core/tests/acceptance.rs::t02_read_before_write_guard` |
| 3a | لغو وسط استریم (ذخیرهٔ `interrupted` + یادآور) | `dg-core/tests/acceptance.rs::t03a_cancel_mid_stream_saves_interrupted_text_and_reminds` |
| 3a2/13c | عدم ذخیرهٔ assistant خالی هنگام لغو | `dg-core/tests/acceptance.rs::t03a2_empty_interrupted_is_not_saved` |
| 3b | لغو در حین شل بدون پروسهٔ یتیم | `dg-core/tests/acceptance.rs::t03b_cancel_during_shell_kills_the_tree_without_orphans` |
| 3c | لغو هنگام انتظار مجوز (F2) | `dg-core/tests/acceptance.rs::t03c_cancel_while_waiting_for_a_permission` |
| 3d | لغو هنگام انتظار پرسش `ask_user` | `dg-core/tests/acceptance.rs::t03d_cancel_while_waiting_for_a_question` |
| 4 | بازیابی crash | `dg-store/tests/recovery.rs::crash_recovery_terminates_every_stale_row` + `dg-core/tests/acceptance.rs::t04_orphan_tool_use_gets_a_synthetic_result` |
| 5 | زنجیرهٔ فال‌بک با خطای تزریقی (429/503/401/400) | `dg-core/tests/acceptance.rs::t05_fallback_chain_reacts_to_each_error_class` |
| 6 | هزینه برابر محاسبهٔ دستی + `unpriced_calls` + `ok=0` | `dg-core/tests/acceptance.rs::t06_cost_matches_manual_calculation` |
| 7 | compaction کامل (`core.compact`) | `dg-core/tests/acceptance.rs::t07_compaction_prunes_and_preserves_invariants` |
| 8 | migration و حذف CASCADE/فایل‌ها | `dg-store/tests/schema.rs` |
| 9 | ماتریس مجوز + سطح ابزار + junction + git | `dg-permissions/tests/matrix.rs` + `dg-tools/tests/permissions.rs` |
| 10 | sequencer و اشتراک بدون شکاف | `dg-bus` unit tests + `dg-core/tests/acceptance.rs::t10_subscribe_filters_by_session_without_gaps` |
| 11 | compaction سه‌گانه و crash | `dg-store/tests/compaction_chain.rs` + `dg-agents/src/request.rs` + `dg-core/tests/acceptance.rs::t11_compaction_prunes_and_keeps_one_summary_first` |
| 12 | پروتکل نوشتن (crash injection، race، revert، move) | `dg-tools/tests/write_protocol.rs` (5 tests) |
| 13a/b | پیام میان‌نوبتی (پایان نوبت / حین ابزار) | `dg-core/tests/acceptance.rs::t13a_*`, `t13b_*` |
| 13d | golden ادغام نقش در هر ۴ پروتکل | `dg-providers/tests/adapters.rs::role_merging_has_no_consecutive_same_role_across_all_protocols` |
| 14 | Trust و taint چسبنده | `dg-core/tests/acceptance.rs::t14_trust_gates_every_project_input`, `t14b_run_taint_is_sticky_and_per_run` |
| 15 | سقف keep-awake و نگهداری با شل زنده | `dg-core/tests/acceptance.rs::t15_keep_awake_warns_releases_reacquires_and_holds_for_shell` |
| 16 | `call_uid` و مسیر امن | `dg-core/tests/acceptance.rs::t16_hostile_call_ids_never_reach_the_filesystem` |
| 17 | GC خروجی‌ها/diffs/رازها/blobها | `dg-store/tests/gc.rs` (5 tests) |
| 18 | سکوت استریم و `waiting_network` | `dg-core/tests/acceptance.rs::t18_stream_timeout_and_network_recovery` + `dg-providers/tests/http_server.rs` |

## وضعیت TBVها

- **بسته‌شده در فاز ۱:**
  - **TBV 9 (§7.1):** `openai_responses` رفت‌وبرگشت استریم + ابزار `echo` + usage روی `gpt-4.1-mini` (`api.gapgpt.ir/v1`) موفق بود (`EndTurn`, `uncached=83, output=13`).
  - **TBV 11 (§7.4):** نگاشت `effort` زنده آزموده شد — `gemini-3.5-flash-lite` (`low/medium/high`)، `deepseek-v4-flash` (`low/medium/high`) و `claude-haiku-5-5` (`off/low/medium/high/max`) همگی پذیرفته شدند.
  - **TBV 12 (§7.5):** `thoughts` روی `gemini-3.5-flash-lite`: `thoughtsTokenCount=151`، `candidatesTokenCount=154`، `promptTokenCount=21`.
  - **TBV 28 (§8.4):** سخت‌سازی git (`rewrite_readonly_git` بعد از subcommand، اثبات در `dg-tools/tests/git_hardening.rs`).
  - **TBV 29 (§4.7، §8.3):** دوام rename در ویندوز با `MoveFileExW` + `MOVEFILE_WRITE_THROUGH` (`dg-tools/src/guard.rs::replace_file`).
  - **TBV 31 (§6.6):** ادغام پیام‌های هم‌نقش زنده روی `gemini-3.5-flash-lite`، `deepseek-v4-flash` و `claude-haiku-5-5` پذیرفته شد.
- **جزئی / نیازمند endpoint مستقیم یا مدل استدلالی:**
  - **TBV 7 (§6.2):** `gpt-4.1-mini` غیراستدلالی بود (`opaques=0`)؛ بازپخش reasoning روی مدل استدلالی `openai_responses` و `signature` در Anthropic مستقیم باقی است.
  - **TBV 8 / 30 (§6.4):** روی `api.gapgpt.ir`: `deepseek-v4-flash` (`cache_read=6144/6339`) و `claude-haiku-5-5` (`cache_read=13515`) کش شدند؛ ولی روتر در cache-hit مقدار `input_tokens` را جمع گزارش کرد (`13519 = 4 + 13515`) و روی `hints=false` هم کش برگرداند. آزمون روی Anthropic مستقیم و breakpoint میانی باقی است.

## انحرافات و اصلاحات کلیدی

- انحرافات 1–33 در `DigitalGhost-Phase1-Brief.md` §7 و `STATUS.md` قبلی مستند شده‌اند؛ انحرافات 34–52 در بخش «وضعیت اجرا»ی `DigitalGhost-Phase1-Brief.md` ثبت شده‌اند.
- **اصلاح #50 (انجام‌شده):** `estimate_usage` در `dg-providers/src/executor.rs` اکنون به جای `convert::block_to_text_line` کل محتوای بلوک‌ها و `req.tools` را می‌شمارد (هم‌تراز با `dg-agents::tokens::chars_of_block`) و `tokens_after` در `dg-agents/src/compaction.rs` مستقیماً از `after_chars * ratio` محاسبه می‌شود (لنگر `last_input` پیش از compaction پس از کوچک‌شدن تاریخچه نامعتبر بود).
- **بازبینی #52:** §19.2/§25.6 دربارهٔ تعداد رویداد `RunTainted` (فعلاً «اولین منبع برنده است»).

## نکات برای فاز ۲

- `ConfigService` موردنیاز UI (پشتیبانی دامنهٔ Project/Session در `set_setting`).
- جریان Trust در UI، profile `title`، ویرایشگر زنجیره، و تصمیم GO/NO-GO برای `spikes/gpui-rtl-spike` (0-A).
- پاک‌سازی warningهای manifest مربوط به وابستگی‌های فازهای بعدی پس از فعال‌شدن آن crateها.
