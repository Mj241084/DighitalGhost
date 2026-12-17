# DigitalGhost — Phase 1 Status

> ⚠️ **این فایل کهنه است.** وضعیت زندهٔ فاز ۱ در `DigitalGhost-Phase1-Brief.md` (بخش «وضعیت اجرا» + «شروع سریع سشن ۴») نگه داشته می‌شود. بازنویسی این فایل طبق M10 انجام می‌شود: پیشرفت ۱۰۰٪، جدول پذیرش ۱–۱۸ با نام و مسیر تست، گیت‌های واقعی، انحراف‌ها و وضعیت TBVها.

آخرین به‌روزرسانی: ۱۶ دسامبر ۲۰۲۶ (ادامهٔ فاز ۱ — تکمیل `dg-providers`)
منبع حقیقت: `DigitalGhost — سند معماری.md` (نسخه ۱.۱)

## خلاصه

پیشرفت فاز ۱ (هستهٔ headless): حدود **۵۵٪**.

| بخش | وضعیت | تست |
| --- | --- | --- |
| `dg-types` | کامل | ۵ سبز |
| `dg-store` | کامل | ۴ سبز |
| `dg-bus` | کامل | ۶ سبز |
| `dg-permissions` | کامل | ۲۳ سبز |
| `dg-syntax` | کامل (outline + گرامرها) | ۴ سبز |
| `dg-tools` | کامل (registry + fs + shell + ask_user) | ۲۰ سبز |
| `dg-providers` | **کامل** (SSE + ۴ آداپتور + فهرست مدل + اجراکنندهٔ retry/fallback + circuit + probe) | ۴۶ سبز |
| `dg-agents` | شروع نشده | — |
| `dg-core` | شروع نشده | — |
| `dg-cli` | شروع نشده | — |
| تست‌های پذیرش ۱–۱۸ | ۵ مورد پوشش نسبی (۳، ۵، ۶، ۹، ۱۰) | — |
| به‌روزرسانی سند (§23.2/§23.6 + انحرافات ۱–۲۱) | انجام نشده | — |

**گیت‌های کیفیت (اجرا شده و سبز):**
- `cargo fmt --all -- --check` → پاک
- `cargo clippy --workspace --all-targets -- -D warnings` → **سبز** (فقط هشدارهای cargo در سطح manifest: وابستگی‌های اعلام‌شده ولی هنوز استفاده‌نشده)
- `cargo test --workspace` → **۱۰۸ تست سبز** (types 5، store 4، bus 6، permissions 23، syntax 4، tools 20، providers 46)

---

## این سشن: تکمیل `dg-providers`

`dg-providers` از صفر ساخته شد: §7.1–§7.6 و §24.2/§24.3 پیاده شده‌اند. ساختار crate:

| فایل | کار |
| --- | --- |
| `sse.rs` | پارسر SSE خودنوشته: چند خط `data:` (ادغام با `\n`)، CRLF/`LF`، کامنت، فیلد بی‌نام، مرزهای chunk که وسط خط یا وسط یک نویسهٔ UTF-8 می‌افتند، `[DONE]`. ۶ تست واحد. |
| `convert.rs` | merge-patch (RFC 7386) برای `extra_body`/`params_json`/`effort_map`، خواندن/نوشتن مسیر نقطه‌ای (`a.b.c`)، نگاشت نام ابزار canonical ↔ provider (الفبای `[a-zA-Z0-9_-]`، برش ۶۴ با پسوند hash چهارنویسه‌ای برای یکتایی)، متن جانشین بلوک‌های غیرمتنی. |
| `quirks.rs` | `quirks_json → Quirks`، هدرهای احراز (`bearer`، `x-api-key`، `x-goog-api-key`، `query:<name>`، `header:<Name>`، `none` + `anthropic-version`)، `drop_params`+`learned_drop`، `stream_idle_timeout_s`، `models_path`، `cache_mode`، نگاشت effort. |
| `errors.rs` | طبقه‌بندی جدولی §7.6 (۴۲۹/۵xx/۴۰۱/۴۰۲/۴۰۰/۴۲۲/۴۰۴)، تشخیص سرریز کانتکست، content filter، quota، و **استخراج نام پارامتر ردشده** برای `learned_drop`؛ `Retry-After`. |
| `http.rs` | کارخانهٔ کلاینت (connect timeout، TCP keepalive، HTTP/2 keepalive، pool idle، proxy per endpoint)، `send_stream`/`get_json`، و **probe اتصال** (TCP). |
| `openai_chat.rs` | `POST {base}/chat/completions`: system/developer، ابزارها، `stream_options.include_usage`، `max_tokens` یا `max_completion_tokens`، `reasoning_effort`؛ تبدیل نتیجهٔ ابزار به پیام `role=tool`؛ ادغام پیام‌های هم‌نقش؛ دیکد `reasoning_content`/`reasoning` + `tool_calls` تکه‌تکه + usage با `cache_fields`. |
| `anthropic.rs` | `POST {base}/v1/messages`: بلوک‌های system، `cache_control` روی system+tools+آخرین بلوک آخرین پیام، `tool_use`/`tool_result`، بازپخش thinking با `signature`، و محدودیت §7.4 (`max_tokens > budget_tokens` و حذف `temperature`/`top_p`/`top_k` با thinking). |
| `gemini.rs` | `POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse`: `systemInstruction`، `functionDeclarations`، `functionResponse` **با نام تابع** (نگاشت `call_id → name`)، بازپخش `thoughtSignature` به‌صورت `Opaque`، `generationConfig`. |
| `openai_responses.rs` | `POST {base}/responses`: آیتم‌های `message`/`function_call`/`function_call_output`/`reasoning`، دیکد `response.*` (شامل `reasoning_summary_text.delta` و `function_call_arguments.delta`). |
| `stream.rs` | درایور SSE→StreamEvent با idle-timeout و لغو، `Decoder` چندریختی چهار پروتکل، جمع‌آوری پاسخ (`Assembled`)، `decode_chunks`/`scripted_stream` برای fixture و mock. |
| `models.rs` | فهرست مدل هر پروتکل با صفحه‌بندی (`after_id`/`has_more` برای Anthropic، `pageToken` برای Gemini، `/models` برای OpenAI). |
| `circuit.rs` | circuit breaker هر endpoint: `closed` → `open` پس از `net.circuit_failures` → `half_open` پس از `net.circuit_open_s`. |
| `executor.rs` | `ModelCaller`: resolve chain (`Profile`/`Model`)، انتخاب کلید (ترتیب صریح یا round-robin روی کلیدهای سالم)، اجرای هر گام با سقف تلاش، طبقه‌بندی خطا و اقدام متناظر، backoff با jitter، `Retry-After`، سلامت کلید، `learned_drop`، semaphore سراسری/endpoint، رویدادها، ثبت usage و هزینه. |

### جزئیات اجرایی مهم

- **زنجیره و کلید:** کلید `invalid` تا ویرایش دستی برنمی‌گردد؛ کلید `cooldown` بعد از پایان مهلت خودکار `ok` می‌شود؛ ۴۲۹ مهلت را از `Retry-After` می‌گیرد. خطاهای شبکه هرگز به سلامت کلید یا سقف تلاش گام دست نمی‌زنند (§24.2).
- **`waiting_network` (§24.3):** با خطای شبکه، circuit به‌روز می‌شود؛ اگر گام دیگری از زنجیره endpoint سالم داشته باشد همان‌جا ادامه می‌یابد؛ اگر همهٔ endpointهای زنجیره `open` شوند وارد `waiting_network` می‌شود (رویداد `NetworkState` + probe با backoff ۵→۳۰ ثانیه، سقف `net.wait_max_min`).
- **سکوت استریم مبهم (§24.2):** خطای idle با probe تفکیک می‌شود؛ probe ناموفق ← `network`، probe موفق ← `timeout` با **یک** تلاش مجدد روی همان گام و سپس گام بعدی.
- **رویدادها:** `ModelCallStarted`/`ModelCallFinished` برای هر تلاش (موفق و ناموفق)، `FallbackSwitched` بین گام‌ها، `UsageRecorded` با جمع‌های سشن، `NetworkState` برای circuit/`waiting_network`. delta‌های استریم از مسیر `CallCtx.deltas` می‌روند (`DeltaSink`).
- **usage:** هزینه با فرمول §7.5 و قیمت‌های مدل؛ تماس بدون قیمت `cost_usd = NULL`؛ اگر provider usage ندهد تخمین `chars ÷ 3.5` با `estimated = 1` ثبت می‌شود. هم تماس موفق و هم ناموفق ثبت می‌شوند.
- **خطای نهایی زنجیره:** علت اصلی (کلاس خطای اولین گام ناموفق) برگردانده می‌شود، نه خطای آخر؛ پیام با «all N chain steps failed» علامت می‌خورد.
- **Opaque:** آداپتور آن را با `remote_id` می‌سازد و اجراکننده `model_id` داخلی را جای آن می‌گذارد تا قاعدهٔ «فقط همان endpoint+model» (§6.2) با شناسهٔ داخلی دقیق باشد.

### تست‌های `dg-providers` (۴۶ تست)

- **واحد (۲۲):** پارسر SSE (۶)، merge-patch و نگاشت نام ابزار، quirks و احراز، طبقه‌بندی خطا و تشخیص پارامتر ردشده، circuit (۲)، جمع‌آوری tool call نامعتبر.
- **fixture طلایی (۱۳، `tests/adapters.rs` + `tests/fixtures/*.sse`):** برای هر ۴ پروتکل یک بدنهٔ SSE ضبط‌شده که در chunkهای ۵–۱۱ بایتی تغذیه می‌شود (آزمون مرزها): متن، reasoning، tool call تکه‌تکه، usage، و Opaque. علاوه بر آن تست ساخت بدنهٔ درخواست (پیام tool، ادغام هم‌نقش، `max_tokens` بالای بودجهٔ thinking، `cache_control`، `functionResponse` با نام تابع، بازپخش `thoughtSignature`، `drop_params`) و مورد Anthropic بدون `signature_delta` (یافتهٔ 0-B).
- **اجراکننده با mock provider (۸، `tests/executor.rs`):** تلاش مجدد روی `overloaded`، سوئیچ فال‌بک پس از اتمام سقف گام، `401 → key invalid → کلید بعدی`، `context_length` پایانی و بدون تلاش مجدد، `learned_drop` + تلاش مجدد، ورود به `waiting_network`، لغو حین فراخوانی، عبور delta به `DeltaSink` و ثبت تخمین.
- **ترابری واقعی (۳، `tests/http_server.rs`):** سرور محلی HTTP/1.1 (بدون axum) — ۴۲۹ با `Retry-After` و سپس استریم موفق سرتاسری، endpoint مرده ← گام بعدی بدون آسیب به کلید (§24.7/2)، و استریم ساکت ← idle-timeout با probe موفق ← یک تلاش مجدد و خطای `timeout`.

### تغییرات در crateهای دیگر
- **`dg-store`**: `model_prices` از `repo_entities` دوباره صادر شد (`pub use repo_entities::model_prices;`) تا اجراکنندهٔ ارائه‌دهنده همان نگاشت قیمت را استفاده کند و تکرار منطق نشود. هیچ تغییر رفتاری و هیچ دسترسی SQLite جدیدی اضافه نشد.
- **`Cargo.toml` ریشه**: ویژگی‌های `http2` و `socks` به `reqwest` اضافه شد (§24.4: keepalive HTTP/2 و پروکسی `socks5://`).

---

## انحرافات جدید از سند (نیاز به ثبت)

13. **probe اتصال فقط TCP است، نه TCP+TLS**: §24.2 «آزمون اتصال فقط TCP و TLS به میزبان» می‌خواهد. probe فعلی (`http::tcp_probe`) فقط اتصال TCP را می‌آزماید، چون probe لایهٔ TLS به وابستگی مستقیم `rustls`/`tokio-rustls` (و انتخاب backend رمزنگاری) نیاز دارد و در این سشن اضافه نشد. اثر: در شبکه‌ای که TCP را می‌پذیرد ولی TLS را می‌بندد، سکوت استریم «timeout سمت provider» تشخیص داده می‌شود نه «network». نقطهٔ تغییر یک تابع است.
14. **proxy «system» در عمل env است**: `net.proxy = system` به پیش‌فرض reqwest واگذار می‌شود (متغیرهای محیطی `HTTP_PROXY`/`HTTPS_PROXY`). خواندن پروکسی سیستم ویندوز از رجیستری انجام نمی‌شود؛ اگر لازم شد در `dg-core` با crate `windows` اضافه شود. `none` و آدرس صریح `http://`/`socks5://` کار می‌کنند (feature `socks` به reqwest اضافه شد).
15. **بلوک `Image` در پرامپت به متن تبدیل می‌شود**: §7.8 برای مدل بدون vision جانشین متنی می‌دهد و §6.2 می‌گوید بایت‌ها از فروشگاه تصاویر خوانده می‌شود؛ چون فروشگاه تصاویر فاز ۳ است، آداپتورها بلوک `Image` را به `[image <id>]` تبدیل می‌کنند (بدون data URL). اتصال resolver تصاویر در فاز ۳ و همراه `look`/`vision` انجام می‌شود.
16. **ترتیب merge-patch پیشنهاد** (§7.2 فقط فهرست می‌کند، ترتیب را نگفته): `quirks.extra_body` → `params_json` گام زنجیره → patch سطح effort؛ یعنی پارامتر گام بر extra_body endpoint غالب است و effort آخرین حرف را می‌زند.
17. **زنجیرهٔ ایجنت اصلی (وقتی `model.main_fallback_chain` روشن است)** از profile با نام `main` خوانده و **پس از** مدل انتخابی سشن اضافه می‌شود (خود مدل انتخابی همیشه گام اول می‌ماند).
18. **`learned_drop` در `quirks_json` نوشته می‌شود**: پس از خطای ۴۰۰ دربارهٔ پارامتر ناشناخته، نام پارامتر به `learned_drop` افزوده و ردیف endpoint با `upsert_endpoint` به‌روز می‌شود؛ `created_at` دست‌نخورده می‌ماند (ON CONFLICT آن را به‌روز نمی‌کند).
19. **`cache_fields` قالب دارد**: اگر `quirks.cache_fields` یک object باشد، کلیدهای `input`/`cache_read`/`cache_write`/`output`/`reasoning` به مسیر نقطه‌ای داخل usage نگاشت می‌شوند (مثل DeepSeek: `prompt_cache_miss_tokens`/`prompt_cache_hit_tokens`)؛ کلید غایب به نام استاندارد OpenAI برمی‌گردد. قالب آرایه‌ای پشتیبانی نمی‌شود.
20. **تلرانس پارسر در برابر آشغال**: خطوط SSE که JSON معتبر نیستند (keep-alive یا نویز router) بی‌صدا نادیده گرفته می‌شوند تا یک خط اضافی کل فراخوانی را نسوزاند؛ فقط objectهای `error` خطا می‌سازند.
21. **Gemini با `finishReason: STOP` و فراخوانی تابع، `stop = tool_use` می‌گیرد** (نه `end_turn`) تا UI و حلقهٔ ایجنت معنای درست را ببینند.

(انحرافات ۱–۱۲ سشن‌های قبلی سر جای خود هستند.)

**یادآوری:** به‌روزرسانی خود سند (§23.2، §23.6 و ثبت انحرافات ۱–۲۱ در متن) همچنان انجام نشده و کار باقی‌ماندهٔ فاز ۱ است.

### [TBV] باقی‌مانده در `dg-providers`

- **[TBV ۷]** `Opaque` در `openai_responses` (آیتم reasoning رمزگذاری‌شده) فقط با fixture آزمایش شده؛ endpoint واقعی تست نشده.
- **[TBV ۸/۳۰]** `cache_control` Anthropic: breakpointها روی system+tools+آخرین بلوک آخرین پیام زده می‌شود؛ **breakpoint میانی متحرک** و پنجرهٔ lookback (~۲۰ بلوک) پیاده نشده. حداقل طول قابل‌کش (۱۰۲۴ توکن) بررسی نشده.
- **[TBV ۹]** `openai_responses`: شکل رویدادها طبق سند پیاده شد؛ با endpoint واقعی راستی‌آزمایی نشده.
- **[TBV ۱۱]** نگاشت effort: پیش‌فرض‌های `Protocol::default_effort_map` استفاده می‌شوند؛ محدودیت‌های واقعی هر provider (مثل `top_k` با thinking) با مستندات روز تطبیق نشده.
- **[TBV ۲۸]** سخت‌سازی git و **فیلترهای `.gitattributes`** مربوط به `dg-permissions` است و سر جای خود می‌ماند.
- **[TBV ۲۹]** دوام rename روی NTFS (`MOVEFILE_WRITE_THROUGH`) مربوط به `dg-tools`/`dg-store` است.

---

## انجام‌نشده

### `dg-agents`
- حلقهٔ §6.1 (`begin_turn`، `drain_inbox`، `ensure_context_budget`، `build_request`، `call_model`، اجرای ابزارها با گروه‌بندی Parallel/Serial/Exclusive **از طریق `ToolRegistry::execute`** و ذخیرهٔ نتایج به ترتیب فراخوانی، `finish_turn` با بخش بحرانی گذار به idle + بررسی inbox، `max_steps`، پاسخ خالی).
- context manager (EMA تخمین توکن، آستانهٔ compaction، `context_length` → compaction اجباری).
- compaction (§6.5): انتخاب بخش قدیمی، هرس نتایج > ۲۰۰۰ کاراکتر، خلاصه با profile `compaction`، Summary با `role=user` و **بزرگ‌ترین seq**، `commit_compaction`، `complete=0`، انتقال تصاویر پین‌شده، رویداد `ContextCompacted`؛ قاعدهٔ «تاریخچهٔ فعال = [آخرین Summary] + پیام‌های بعد از `to_msg_seq`».
- system prompt انگلیسی + snapshot، یادآورهای پویا فقط هنگام تغییر، Trust (§27.7)، taint چسبندهٔ run (§19.2/§25.6)، `call_uid`، keep-awake (§9.5)، گزارش هزینه.
- `build_request` باید قاعدهٔ `Opaque` را اعمال کند (فقط endpoint+model یکسان) و `ModelCaller` را با `CallTarget::Model` (ایجنت اصلی) یا `Profile` صدا بزند.

### `dg-core`
- رجیستری تنظیمات §27.3 + `config.toml` با `toml_edit` + لایه‌ها + Trust (§27.7) + تولید `config.schema.json`.
- پر کردن `ProviderSettings` (§28.5/§28.11) از رجیستری و ساختن `ModelExecutor` + `ProviderRegistry`.
- `CoreHandle` کامل (§2.3) شامل `shell_list/tail/kill` روی همان `ShellManager` هر سشن.
- session manager: یک main run به‌ازای سشن، inbox، وضعیت مشتق‌شده، cancel Turn/All.
- سیم‌کشی bus/store/providers/tools/permissions/agents + mock provider برای CLI/تست.
- هنگام ساخت `ToolCtx` همهٔ فیلدها پر شوند: `session_id، run_id، turn_id، project_root، policy، mode، cancel، call_id، call_uid، events، store، permissions، guard، shell_manager، redactor، settings، project_trusted، shell_flavor، max_payload_bytes، permission_timeout`.
- `ShellManager::new(session_id)` به‌ازای هر سشن ساخته شود (نه سراسری).
- shutdown تمیز (§4.7): `cancel_turn(All)` → انتظار بسته‌شدن Job Objectها → barrier `Immediate` با سقف ۳ ثانیه.

### `dg-cli`
- `--version`، `--dump-config`، `run --project <dir> --mock <scenario>` برای سناریوهای پذیرش.

### تست‌های پذیرش (۱–۱۸ §21)
| # | وضعیت فعلی |
| --- | --- |
| ۱ حلقهٔ read→edit→test با mock | انجام نشده (نیاز به agents+core+cli) |
| ۲ گارد `not_read`/`partial_read`/`stale` + تغییر بیرونی | منطق در `guard.rs` هست؛ تست نوشته نشده |
| ۳ لغو وسط استریم/ابزار بدون فایل نیمه‌نوشته/بدون پروسهٔ یتیم | **پوشش نسبی** (Job Object، ۱۰ چرخهٔ لغو ConPTY، promote→kill، و اکنون لغو حین فراخوانی مدل در `dg-providers`) |
| ۴ بازیابی crash | منطق در store هست؛ تست نوشته نشده |
| ۵ زنجیرهٔ فال‌بک با خطاهای تزریقی | **پوشش نسبی**: ۴۲۹/۵۰۳/۴۰۱/سکوت استریم/شبکه در mock و سرور محلی آزموده شد؛ راستی‌آزمایی با endpoint واقعی باقی است |
| ۶ گزارش هزینه | `compute_cost`/`build_usage_report` + ثبت هزینهٔ واقعی در `dg-providers` تست شده؛ سرتاسری نه |
| ۷ compaction | منطق store هست؛ خود compaction نوشته نشده |
| ۸ migration + حذف CASCADE/یتیم | migration تست شده؛ تست حذف سشن/عمق ۲ نوشته نشده |
| ۹ موتور مجوز جدولی | طبقه‌بند شل/path/engine سبز؛ تست‌های سرتاسری ابزار (grep/glob/outline خارج ریشه، git fixture) باقی |
| ۱۰ sequencer | تست‌ها سبز |
| ۱۱ compaction سه‌گانه/crash | انجام نشده |
| ۱۲ پروتکل نوشتن (crash-injection، رقابت دو run، move معکوس) | منطق پایه هست؛ تست نوشته نشده |
| ۱۳ حلقه (inbox در آخرین call_model، interrupted خالی، golden ادغام نقش) | انجام نشده (fixtureهای ادغام نقش در آداپتورها هست) |
| ۱۴ Trust/taint | انجام نشده |
| ۱۵ سقف keep-awake | انجام نشده |
| ۱۶ `call_uid` با `call_id` خطرناک | زیرساخت ULID هست؛ تست نوشته نشده |
| ۱۷ GC | توابع هست (`gc_*` در `dg-store`)؛ تست‌ها نوشته نشده |
| ۱۸ سکوت استریم با پراکسی | **پوشش نسبی**: سکوت استریم + probe در `tests/http_server.rs`؛ نسخهٔ پراکسی تزریق‌کنندهٔ خطا باقی |

---

## نکات مهم برای سشن بعد

### ترتیب پیشنهادی ادامه
1. `dg-agents`: context/compaction + حلقه (با `ToolRegistry::execute` و `ModelCaller`) + system prompt + Trust/taint + keep-awake.
2. `dg-core`: رجیستری تنظیمات + لایه‌ها + Trust + `CoreHandle` + سیم‌کشی + mock provider.
3. `dg-cli` و سناریوهای پذیرش ۱–۱۸.
4. به‌روزرسانی سند (§23.2، §23.6، انحرافات ۱–۲۱) و اجرای دوبارهٔ fmt/clippy/test.

### محیط و ابزارها
- Shell ابزار `terminal` روی این ویندوز **bash (git-bash)** است؛ دستورات POSIX. `cargo`/`rustc` 1.100.1؛ ادیشن ۲۰۲۴ (let-chain در دسترس است).
- **`write_file` روی فایل‌های موجود گاهی خطای stale می‌دهد** (حتی بعد از read و بعد از یک بار `patch`). راه‌حل سریع: `rm` فایل با terminal و بعد `write_file`، یا `patch` برای تغییرات کوچک.
- دستورهای کیفیت: `cargo fmt --all`، `cargo fmt --all -- --check`، `cargo clippy --workspace --all-targets -- -D warnings`، `cargo test -p <crate>`.
- `cargo test -p dg-providers` حدود ۷ ثانیه طول می‌کشد (تست‌های شبکه/پروسهٔ واقعی).
- `cargo clippy --workspace` فقط هشدارهای سطح manifest می‌دهد (`tracing`، `toml`، `toml_edit`، `notify`، `base64`، `percent-encoding`، `proptest`)؛ این‌ها در `dg-core`/UI مصرف می‌شوند.
- `reqwest` ویژگی‌های `http2` و `socks` گرفت (برای §24.4). `dg-providers` به `dg-store` وابسته است (فقط repository/usage/key-health)، که در قواعد §3.2 ممنوع نشده (ممنوعیت فقط برای `dg-ui`/`dg-telegram` است).
- اگر postgres/redis مطرح شد: این پروژه SQLite دارد و `Store::open_in_memory(dg_home, batch_ms, batch_ops)` برای تست کافی است. `dg-providers` در تست‌ها از همین مسیر استفاده می‌کند (`tests/common/mod.rs`).
- قلاب تستی مفید: `dg_providers::stream::decode_chunks` (بدنهٔ SSE خام → پاسخ جمع‌آوری‌شده) و `stream::scripted_stream`/`pending_stream` برای mock provider.

### نکات طراحی/پیاده‌سازی
- `Store` ارزان Clone است؛ `Store::enqueue_event` فقط داخل قفل sequencer (bus) صدا زده شود.
- `EventKind` با `#[serde(tag="kind")]` سریال می‌شود؛ نام پایدار هر نوع از `kind_name()` می‌آید.
- `ToolRegistry::execute` تنها جایی است که ابزار اجرا می‌شود؛ ابزار هرگز مستقیم از ایجنت صدا زده نشود (§6.3).
- ابزارها خطا را همیشه به‌صورت `ToolOutput::error(code, ...)` با قالب `ERROR[code]: چه شد. چرا. چه باید کرد.` برمی‌گردانند.
- **`ModelExecutor::call` تنها مسیر فراخوانی مدل است**؛ ابزارها/ایجنت‌ها فقط trait `ModelCaller` را می‌بینند. `ModelExecutor::new(store, settings)` آداپتور HTTP هر ۴ پروتکل را می‌سازد؛ `with_registry` برای تزریق mock در تست.
- `ProviderSettings` آینهٔ کلیدهای §28.5/§28.11 است و در فاز بعد باید از رجیستری تنظیمات `dg-core` پر شود (بدون کلید سخت‌کدشده).
- رویدادهای ابزار در `registry.execute` و رویدادهای مدل در `executor` منتشر می‌شوند؛ لایه‌های بالاتر نباید دوباره منتشر کنند.
- `dg-providers` و `dg-agents` فقط با traitهای `dg-types` کار کنند (`Provider`, `ModelCaller`, `EventSink`, `DeltaSink`).
