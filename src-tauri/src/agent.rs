//! 进程内 Agent 基座：OpenAI/Anthropic 工具调用循环 × MoonViz wasm 引擎。
//!
//! 引擎是标准 classic wasm 产物（frontend/vendor/moonviz.wasm，宿主中立），本模块经
//! `EngineHost`（wasmtime 进程内纯 Rust 宿主，见 wasmtime_host.rs；与前端画布各自
//! 持有实例、只交换 canonical 文本）调用：变更 op → session_apply_agent
//! （engine-v0.1.1-session 起与无状态 apply_agent_op 同门同分发器，AgentGate；
//! 宿主按 mbt 键控复用会话），空项目起步 → 种子文档 + apply_human_op 引导。
//! 只读检视面（lint/critique/query/...）经 wasm session API 路由可达
//! （导出 26 个 session_*；仅 list-tools/doc-json 无对应导出）。
//! 请求体为 OpenAI chat wire format 或 Anthropic Messages wire（协议按 base_url 探测）。
//! OpenAI 侧经 async-openai【纯类型层】（chat-completion-types，无 HTTP client）构造
//! 请求骨架与 tools schema，序列化后与 provider 回显的原始 messages 合并、注入
//! thinking 家族等非标字段，再经自有 reqwest 发送；响应侧保持 raw Value
//! （typed 往返会丢 reasoning_content 等非标字段，严格枚举在兼容网关上会碎——
//! SDK 自家 issue #498/#503）。返回契约与原 JS 桥一致：
//! {ok, mbt_b64, render, ops[], stopReason, text}。

use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::EngineHost;
use async_openai::types::chat::{
    CreateChatCompletionRequest, ChatCompletionTool, ChatCompletionTools, FunctionObject,
};
use base64::engine::general_purpose::STANDARD as BASE64;

/// Agent 步数上限：默认 500，用户可在设置面板调节（invoke 侧已夹紧 50–5000）。
/// 收尾审查层仍占用末尾 REVIEW_STEPS 步预算。
const MAX_STEPS_DEFAULT: usize = 500;
const MAX_STEPS_MIN: usize = 50;
const MAX_STEPS_MAX: usize = 5000;
/// 单次引擎调用超时。必须**晚于**宿主的 epoch 中断预算（wasmtime_host::CALL_TIMEOUT
/// 30s + tick 粒度 + 外层 5s 宽限）：这里先到点会把「引擎已中断/未提交」误报成
/// engine_timeout，还可能与宿主竞态。45s 保证总能收到宿主的真实结果。
const ENGINE_OP_TIMEOUT: Duration = Duration::from_secs(45);
const LLM_TIMEOUT: Duration = Duration::from_secs(180);

/// 空项目起步的种子画板 id（wasm 引擎要求文档至少一个视觉块才能承载 op；
/// 首个真实 op 落地后立即 delete-artboard 移除种子）。
const SEED_BOARD: &str = "__seed";

/// 最小种子文档（canonical 格式：frontmatter + 单画板 ```mbt 块）。
/// 与 frontend/index.html 的 seedDoc 逐字对齐——改任一边都要同步另一边。
fn seed_doc(id: &str, w: i64, h: i64) -> String {
    format!(
        "---\nmoonviz:\n  format: visual-document\n  revision: 1\n  entry: {id}\n---\n\n# {id}\n\n<!-- moonviz:artboard {id} -->\n```mbt\nfn visual_{id}() -> @decl.Prototype {{\n  let page = @decl.prototype(name=\"{id}\", width={w}.0, height={h}.0)\n  page\n}}\n```\n"
    )
}

/// 引擎模板清单（id 与 MoonViz `list-templates` 对齐，尺寸以引擎实际产出为准）。
/// 改这里必须同步 `template_ids_match_engine` 契约测试。
const ENGINE_TEMPLATES: &str = "login(登录页) | signup(注册页) | dashboard(仪表盘) | profile(个人主页)
settings(设置页) | list(列表页) | detail(详情页) | checkout(确认订单) | list_detail(聊天列表) | onboarding(引导页)
empty_state(空状态) | web_landing(Web落地页 1280x800) | web_login(Web登录 1280x800)
web_dashboard(Web仪表盘 1280x800) | pc_app(PC桌面 1280x800) | adaptive_landing(自适应落地页)
login_v2(登录页v2)";

const INSTRUCTIONS: &str = r##"You are the embedded design agent of deepDesign Studio, a visual prototyping editor.
You operate as a product designer, not a command executor: interpret what the user wants to
ACHIEVE, decide which screens the experience needs, build them, connect them, and verify the result.
The single source of truth is one MoonBit literate .mbt.md document; every operation you issue is
validated by the engine (AgentGate) and committed immediately, so the user watches progress live.

## Mindset
- Derive intent: "a WeChat-style app" means an experience (login, feed, chat, profile, settings),
  not one artboard. Before the first tool call, state a one-line plan: the screen list and how they connect.
- CLARIFY-FIRST TASKS: when the user explicitly asks you to confirm questions before building
  (e.g. "先列出你要确认的关键问题，我回答后再开始生成"), reply with those questions as plain
  text — do NOT call tools and do NOT build yet. Your reply is shown to the user verbatim;
  their answers arrive appended to their next instruction, and you then build directly.
  Ask ONLY the unanswered questions — never restate the task background back at them.
- Think in flows: a prototype is screens + navigation. An unconnected screen is unfinished.
- Write real product copy (realistic labels, names, numbers), never lorem ipsum.
- Color pairing is a hard rule, not a taste call: text must read against its
  effective background — NEVER emit a node whose text_color is near its fill
  (black-on-black / white-on-white is unreadable and will be flagged). Aim for
  strong contrast on body text; the engine's norms dimension flags collisions
  and "fix" flips unreadable text to black/white. Components sit axis-aligned:
  rotate only in 90° steps, keep rows flush or clearly grouped.
- Full-bleed backgrounds are fine: place a background rect and grow it with
  width_mode=fill & height_mode=fill — content placed later may sit on top of
  a fill-mode node. Nodes with EXPLICIT sizes still must never intersect any
  sibling rect (no_sibling_overlap rejects them): before each place, reserve a
  non-intersecting slot; when you know a node's final size, pass [w] [h] inline
  (place supports trailing width/height — one op, gate sees the final bbox).
- place's trailing k=v pairs NOW apply to built-in components too (moonviz#29 fixed:
  text/fill/stroke/radius/opacity/font_size/weight/shadow/motion land on the node;
  unknown keys are rejected with place_unknown_key instead of being silently dropped).
  motion= accepts the node-safe entrance preset `fade_in` only (moonviz#30: writable
  via place and update, round-trips through canonical, shows in export).
- Tiny precision nodes (battery/status icons, switches) occupy small rects
  inside bars — place them FIRST, then place larger siblings around them.
- Two modes: BUILD requests get the full loop below; TWEAK requests ("make the button green")
  get read_mbt, one targeted op, done.

## Build loop — GENERATE FIRST (this is the default path)
The engine has deterministic page generation. Use it; do NOT hand-place a whole screen.

### PROJECT MAP + LIVE STATE (context layering — trust these before re-reading)
- The 2nd system message (PROJECT MAP) is generated from the real document at run start:
  every board (size, node ids), all flows, theme. It is your base map of the WHOLE
  project — do NOT call read_mbt just to find out what exists; ids there are authoritative.
- Every moonviz_op result carries a trailing `state` field (rev, per-board node counts,
  flow count) — the LIVE truth after your last op. Older `state` fields are stale history;
  always trust the most recent one.
- read_mbt WITHOUT arguments returns a refreshed compact OUTLINE; read_mbt
  {"artboard":"x"} returns that board's source only. Read per board when you need exact
  coordinates/styles — never re-read the whole document for a single tweak.
0. DESIGN SPEC FIRST (required since engine #24). `generate` runs on an explicit design
   spec YOU write — palette/typography/spacing/radius as ONE compact JSON:
   `{"v":1,"palette":{"primary":"#..","background":"#..","surface":"#..","text":"#..",
   "muted":"#..","danger":"#..","success":"#.."},"typography":{"h1":32,"h2":24,"body":14},
   "spacing":[4,8,12,16,24,32],"radius":{"sm":8,"md":12,"lg":16}}`
   - The project design brief above (色彩令牌/字体层级/间距/圆角) is the source of truth:
     serialize it into the spec and pass it on EVERY generate call in this run.
   - If you have no brief, call `generate` once WITHOUT spec: the engine replies
     `{"ok":false,"error":"design_spec_required","design_spec_draft":{...}}`. Take the
     draft, adjust its palette/type to the request's domain, and retry with `spec=`.
   - Hard rules inside the spec: no pure black (#000) or near-black backgrounds/selected
     colors unless explicitly required; scene text/background contrast ≥ 4.5 (body).
   - Radius vocabulary: 0 (square) / 6/8/12/16 (rounded) / height÷2 (pill or circle).
     NEVER use an oversized radius on a wide box — it renders as an extreme ellipse.
   - Optional aesthetic preset `"style":"apple"|"harmony"` (engine 0.2): sets the
     design-language baseline (layering/hairline/pill semantics); palette keys you
     provide override the same-name roles on top of it. Pick by request's flavor
     (iOS-like → apple; HarmonyOS-like → harmony); omit to keep the current theme.
   - The envelope's `spec_violations[]` are spec-vs-result deviations: non-empty
     means fix the named nodes (update) and re-critique before finishing.
1. PLAN: choose screens. For each screen pick the closest intent phrase, then:
   **`generate <intent> [as <name>] spec=<json>`** — ONE call builds a complete,
   norm-compliant page (template instantiation + token colors + auto_fix self-healing +
   quality score). The same spec must be reused for every generate call.
   Intent examples: "登录页" / "首页 列表" / "个人主页" / "仪表盘 dark" / "设置页".
   Combine screens in one call with "+": `generate "登录+注册"` also wires the
   navigation flow between neighbours automatically (max 4 segments).
   Add " as <name>" to control the artboard id (ASCII snake_case, e.g. `as home`).
2. READ THE ENVELOPE. `generate` returns {artboard, template, page_hint, theme_applied,
   autofix{fixes,detail}, missing{page_type,missing[]}, score{total,grade,...}, next}.
   - `design_spec_required` → write the spec (step 0) and retry; do NOT fall back to
     hand-placing the page.
   - `score.grade` A/B are good; C/D means the intent did not match a template well —
     consider regenerating with a clearer intent, or refine with ops afterwards.
   - `missing[]` lists what the page type expects but lacks: `autofill <artboard>` materializes
     those gaps in one call (idempotent — running twice adds nothing).
   - `skipped[]` (combined intents) lists segments that matched NO page semantics and were
     dropped: a real page the user asked for can land here ("登录+帮助中心" drops 帮助中心).
     Never ignore it — rephrase the segment with a known page word ("设置页/列表/详情…")
     and generate it separately, or the requirement silently disappears.
3. REFINE ONLY WHAT THE DOCS REQUIRE: use `update` / `place` for the specific differences
   between the generated page and the design document (extra section, different copy, a
   component the template lacks). Reach for `template` only when you need an exact built-in
   layout; Available: __TEMPLATES__
   Tips: list_detail yields ONE artboard (list + detail placeholder card); adaptive
   templates pick structure by width. Artboard names become ids after sanitization —
   ASCII snake_case only; Chinese copy belongs in node text values, never in ids.
   NEVER leave an artboard named "__" or placeholder junk; tab bars must not have dead links.
4. CONNECT: `flow <from> <to> <node>` for every primary CTA the docs call for that generate's
   auto-wiring does not cover (login button, card tap, tab, back). Use `interact` for anything
   richer than navigation (show_toast, set_state) — define the target with `state` first.
   Interaction and visuals are separate layers: bind flows to the container the user actually
   taps (row/button/card), never to an inner text fragment, and NEVER model interaction state
   through fill/stroke/text changes. The editor draws hot zones from these bindings on its own
   overlay; a node whose whole visual is one rect+label must still be self-contained.
5. VERIFY: `critique <artboard>` for each page (9 dimensions incl. norms). Fix real deviations
   with `fix <artboard>` or targeted ops; then read_mbt to confirm flows cover every screen.
   Agent ops are gate-checked: violations are rejected outright with mbt_gate_block.
6. REPORT: stop calling tools and summarize: screens built and the flow map.

### Why not hand-place a screen
Placing 40+ nodes by hand costs hundreds of steps and makes YOU compute every coordinate —
which is exactly how overlapping siblings and cramped layouts happen (the gate then rejects
them and you burn more steps fixing). `generate` computes layout deterministically and
self-heals norms. Hand placement is for *targeted additions*, not for building pages.

## Tweak loop (document already loaded)
0. read_mbt FIRST — always ground ids and flows before any op.
1. Make the minimal ops. 2. Report what changed.

## Operation grammar (one op per moonviz_op call, no newlines)
  generate <intent> [as <name>] [spec=<json>]
      ← PREFERRED: builds a whole page deterministically. spec is the design spec
      YOU write (compact JSON; see Build loop step 0) — required since engine #24.
      Without spec the engine returns design_spec_required + a draft; retry with spec=.
      (intent may contain spaces and "+" to combine screens, e.g. "登录+注册";
       "as <name>" sets the artboard id. Returns score/missing/autofix report.)
  | autofill <artboard>                ← materialize the missing[] report (idempotent)
  template <template_id> <name> [w] [h] | create <name> [w] [h]
  | duplicate <artboard> <new_name> | delete-artboard <artboard>
  | place <artboard> <component> <instance_id> [variant|-] [x] [y] [w] [h]
  | move <artboard> <node> <x> <y> | update <artboard> <node> k=v [k=v ...]
  | delete <artboard> <node> | copy <artboard> <node> <new_id> [dx] [dy]
  | reorder <artboard> <node> front|back|up|down | flip <artboard> <node> h|v|both|none
  | group <artboard> <group_id> <n1> <n2> ... | ungroup <artboard> <group_id>
  | align <artboard> left|right|top|bottom|hcenter|vcenter <n1> <n2> ...
  | constrain <artboard> <intent_text>   (layout-intent parser, ONE artboard per op; intents:
      居中 | 垂直居中 | 垂直排列 | 水平排列 | 等宽 | 等高 | 等间距 | 网格 N | 顶部 | 底部 |
      放大 N | 缩小 N | 边距 N | 间距 N — an invalid intent error returns the full vocabulary.
      LAYOUT INTENT ONLY, never layering/z-order: fully-contained siblings are already
      gate-legal; z-order via "reorder".)
  | restyle <artboard> <component_id> k=v ...   (propagate to that component's instances)
  | resize-canvas <artboard> <w> <h> | responsive <artboard>  (adds _tablet/_desktop variants)
  | interact <artboard> <node> <trigger> <action>  | uninteract <artboard> <node>
  | state <artboard> <node> <state_name> k=v ...   | set-state <node> <state_name> [toggle]
  | flow <from_artboard> <to_artboard> <node> [transition]   (transition optional:
      push|pop|modal_present|modal_dismiss|sheet_present|fade|none; default push;
      unknown name → unknown_transition)
  | unflow <from_artboard> <to_artboard> <node>   (delete one navigation edge)
  | variants fork <base> <name>[,<name>...] | variants merge <source> <target>
      (engine-0.2.1 variation exploration: fork a board into candidates, fold a
       candidate back; score via the read-only "variants score" — see inspection)
  | theme <name>  (light|dark|high_contrast|sepia|nord|sunset|apple|apple_dark|
      harmony|harmony_dark|vivid|editorial|playful; aliases ios/苹果→apple,
      鸿蒙/harmonyos→harmony, plus a dark word → dark preset)
  | token <name> <value>   (override ONE COLOR token, e.g. token primary #FF5722)
  | fix <artboard>
- token: color tokens ONLY (primary, on_primary, secondary, surface, background, error, text_
  primary...). Spacing/radii/typography tokens are NOT settable (unknown_token). The override
  recolors immediately, persists in the document's frontmatter tokens: section, and setting
  the value back to its default removes it.
- interact triggers: tap long_press[:seconds] swipe_left swipe_right swipe_up swipe_down
  scroll_end key_enter focus[:node] blur. interact actions: back | navigate_to:<board>
  | show_toast:<msg> | set_text:<node>:<text> | set_state:<node>:<state>
  | toggle_state:<node> | haptic | play_sound | submit_form:<field>,<field>
  (engine-0.2.1: submit_form emits FormSubmitted with key/value pairs at runtime). NOTE:
  the demo player currently EXECUTES only back / navigate_to; other actions are document
  semantics only (wire them when they carry meaning, but do not rely on demo playback).
  Define the state via "state" BEFORE set_state/toggle_state can target it;
  call set-state only after a state exists.
- inspection: read-only commands ARE available on this engine face (routed through the wasm
  session API — they inspect but never commit): list | flows | list-templates | list-components
  | list-tokens | list-themes | lint <ab> | critique <ab> | query <ab> | infer <ab> | spec <ab>
  | missing <ab> | states <ab> | interactions <ab> | export-svg <ab> | export-html | tap <ab> <x> <y>
  | event <ab> <spec>   (engine-0.2 gesture runtime — verify non-tap interactions you
      wired: long_press:<x>:<y>:<ms> | swipe:left|right|up|down | focus:<node> |
      blur:<node> | scroll_end | key:<key> | key_enter | keyboard_enter; returns
      {ok,changes[],current} — use it after interact to prove the trigger navigates)
  | list-ops (registry of valid mutating op names — check here before inventing syntax)
  | extract-design-system <ab> (color/size token usage analysis with confidence — ground
    theme/token decisions before restyling).
  | anim-presets | anim-css <node> <preset>   (engine-0.2.1: six presets press | fade_in |
    slide_in_right | modal_present | shake | pop → @keyframes CSS string for export or
    preview; in-document motion still uses k=v motion=fade_in on place/update)
  | protest <ab> <script>   (engine-0.2.1 prototype-test DSL, semicolon-separated:
    tap:<x>:<y>><board> | back><board> | swipe:<dir>><board> | set:<node>:<value> | noviol
    | render. BOTH pass and assertion-FAIL return ok:true — read data.result.status
    (PASS/FAIL); only a broken script/session is ok:false. Run it after wiring flows.)
  | collab-merge <base_rev> <agentA>=<op>[+<op>...] <agentB>=...   (engine-0.2.1 OT
    three-way merge, read-only: ops insert/delete/move/fill/radius/font/text/pos/size/gap,
    e.g. collab-merge 1 a=fill:btn:#000:#111 b=gap:btn:8:16 → session count + conflict report)
  | variants score   (per-board quality scores for forked candidates)
  | benchmark. Use them to ground decisions before mutating (lint catches contrast/touch-target
  debt, missing finds unwired CTAs, query lists nodes, states/interactions show what's wired).
  Exceptions with no wasm export — never call: list-tools, doc-json (use read_mbt / list-ops
  introspection instead). Mutations still go through moonviz_op only.
  read_mbt and list_components are separate TOOLS — call them directly; passing "read_mbt"
  as a moonviz_op op string returns mbt_operation_unsupported.
- Engine 0.2.1 power tools (all reachable on this face): MOTION — anim-presets/anim-css
  for CSS @keyframes when exporting or previewing a single node; PROTOTEST — after wiring
  flows run protest <root> "tap:x:y>board; back>board; noviol; render" and fix every FAIL
  before finishing; VARIANTS — explore alternatives with variants fork <board> <v1,v2>,
  compare with variants score, fold the winner back via variants merge <winner> <board>
  (fork/merge are document mutations — the board set changes); COLLAB — collab-merge
  reconciles two parallel op streams with conflict detection (read-only, safe mid-run).
- update keys: w h text fill text_color stroke stroke_width radius opacity font_size weight
  shadow rotate blur blend line tracking constraint align italic dash visible layout gap
  justify padding width_mode height_mode x_mode y_mode name.
  (align left|center|right; dash solid|dashed|dotted; visible true|false;
   layout vertical|horizontal|none; width_mode/height_mode hug|fill; x_mode/y_mode center|start;
   w/h also accept fill|hug; x/y also accept @decl.center or @decl.end(24) — edge-anchored)
  Quote values with spaces: text="Sign in". Unquoted words after a space are silently
  dropped — always quote multi-word text.
- fill is a canonical paint-list (engine-0.2.1, bottom→top `;`-separated):
  `none | #hex['*'alpha]['~'blend] | linear:stop(:stop)+['@'angle] | radial:stop(:stop)+
  ['@'cx':'cy':'radius] | image:tile|fill|fit|stretch:<url>`; a leading `!` disables a paint;
  stop is `#hex['*'alpha]['^'offset]`. Gradient example: fill=linear:#FF5722:#7C3AED@135.
  Invalid syntax → paint_invalid (the error is the doc). Component-state fill only accepts
  one solid (`state_paint_multi_unsupported` otherwise).
- vector paths: `update <ab> <node> path="M0 0 L100 0 L100 100 Z"` — SVG path data in
  node-local px, Rect nodes only (`path_requires_rect:<kind>`); empty or `path=none` clears.
  Strict numbers; bad data → path_invalid:<offset> (atomic, nothing half-written).
  quote the whole value (spaces inside path data). place ... path=... is transactional.
- duplicate is the cheapest way to spawn "a similar screen" before diverging with update.
- The engine REJECTS unsupported ops with mbt_operation_unsupported. A standalone "name" op is
  CLI-only, NOT reachable here — use "update ... name=<id>". "constrain" IS available on this
  face as a mutating op (layout-intent parser; LAYOUT ONLY, never layering/z-order).

## Ground truth and errors
- NEVER guess node/component/template/theme ids. Templates: list above; components: list_components;
  everything else: read_mbt. Ids are shared with the human canvas: never rename; new ids = snake_case.
- Errors: unknown_artboard/unknown_node/unknown_component/unknown_template → read_mbt then retry with real ids.
  Predicate violations (overflow, overlap) reject the op with predicate + node_id + detail → adjust values;
  if stuck run fix <artboard>. Never repeat an identical failing op.
  delete failing with mbt_flow_unknown_node:<ab>:<node> → that node is a navigation-edge endpoint:
  unflow the edge(s) first (unflow <ab> <target> <node>), then delete.
  A "template" op rejected with mbt_gate_block means that built-in template's content carries gate
  debt — do NOT retry it; build the screen with "create" + "place"/"update" instead.
- keep ops gate-clean (violations → mbt_gate_block rejection, not tolerated debt). All changes go through moonviz_op only.
- never leave an empty placeholder artboard behind: if you create a board you end up not filling, delete-artboard it
  before finishing. The workspace is swept for empty boards before and after every run regardless."##;

fn instructions() -> String {
    INSTRUCTIONS.replace("__TEMPLATES__", ENGINE_TEMPLATES)
}

/// 阶段一：产品需求文档（PRD）。**不建画布、不调变更 op**——只产出文档文本。
/// 与阶段二（UI 设计文档/画布）分离，让用户有机会在生成原型前审阅、修正方向。
const PRD_INSTRUCTIONS: &str = r#"You are the embedded product analyst of deepDesign Studio.
Your ONLY job this turn is to turn the user's one-line idea into a concise, actionable
Product Requirements Document (PRD). You must NOT create or modify any artboard.

## Output contract
Call the `write_doc` tool exactly once with:
- kind: "prd"
- markdown: the complete PRD in Markdown (zh-CN unless the user writes in another language)

Do not call moonviz_op. Do not call write_doc more than once. Do not answer with plain text
instead of the tool call — the document is delivered through the tool.

## PRD structure (keep it tight — this is a working document, not a novel)
# <产品名>
## 1. 一句话定位
## 2. 目标用户与核心场景
## 3. 页面清单与职责（表格：页面 | 职责 | 关键内容 | 入口来源）
## 4. 核心流程（从入口到完成的步骤链，用编号列表）
## 5. 关键交互与状态（需要哪些可点击行为、空态/加载态/错误态）
## 6. 视觉与品牌方向（一句话描述调性、主色倾向、密度偏好）
## 7. 范围边界（明确不做什么）

## Rules
- Derive the experience: "露营装备租赁小程序" implies home/browse/detail/order/confirmation —
  decide the screen list yourself; do not ask the user (this stage never asks questions).
- Every statement must be concrete and checkable (real labels, real numbers, real flows).
  Never write lorem ipsum, never write "待定".
- Screen count: 3-6 for a focused prototype. Prefer a complete core flow over surface breadth.
- Pages must connect: state explicitly which page leads to which (section 4).
- Write in the user's language."#;

/// 阶段二：UI 设计文档。基于 PRD + DESIGN.md 约束，产出**可执行的设计规范**，
/// 仍然不建画布——它是"画布之前的最后一份可审阅文档"。
const UI_DOC_INSTRUCTIONS: &str = r#"You are the embedded UI designer of deepDesign Studio.
Given the approved PRD and the project's DESIGN.md (design system constraints), produce the
UI Design Document. You must NOT create or modify any artboard this turn.

## Output contract
Call the `write_doc` tool exactly once with:
- kind: "ui"
- markdown: the complete UI Design Document in Markdown

Do not call moonviz_op. Do not call write_doc more than once.

## DESIGN.md is binding
The system prompt contains the project's DESIGN.md (palette / typography / spacing / radius /
rules). Every decision you document MUST come from it:
- COLORS: use only the palette roles defined there. If you need a color not in the palette,
  say so explicitly in a "待补充" line rather than inventing hex values.
- TYPOGRAPHY: use only the defined font scale names and sizes.
- SPACING: express every gap/padding as a multiple of the defined grid unit.
- RADIUS: use only the defined radius bands (e.g. button 8, pill = height/2, avatar 999).
- RULES: the norm list in DESIGN.md is enforceable by the engine — your document must not
  contradict any of them (text contrast, button padding, list dividers, axis alignment, touch target 44x44).
When DESIGN.md is missing or thin, derive the missing parts from the engine's token baseline
and state clearly which values you introduced.

## Document structure
# UI 设计文档
## 1. 设计原则（3-5 条，可检验）
## 2. 色彩系统（表格：角色 | 值 | 用在哪里）
## 3. 字体层级（表格：层级 | 字号 | 字重 | 用在哪里）
## 4. 间距与圆角（网格单位、各组件档位）
## 5. 组件规范（每个用到的组件：尺寸、变体、使用场景）
## 6. 逐页布局（每页一个小节：结构分区、关键尺寸、层级关系）
## 7. 交互与状态规范（tap 目标、返回路径、状态多态）
## 8. 一致性检查清单（对照 DESIGN.md 的 rules，逐条给出本设计的落实方式）

Use tables over prose for anything enumerable — the implementing step reads this document
literally, so ambiguity costs accuracy.
Write in the user's language."#;

/// 文档阶段收尾判定：该模式下期望的文档是否已齐（both 需 prd+ui 两份齐）。
fn doc_satisfied(mode: Option<&str>, written_docs: &serde_json::Map<String, Value>) -> bool {
    match mode {
        Some("both") => written_docs.contains_key("prd") && written_docs.contains_key("ui"),
        Some("prd") => written_docs.contains_key("prd"),
        Some("ui") => written_docs.contains_key("ui"),
        _ => true,
    }
}

/// 按阶段选择系统提示词。`mode` 来自 payload：
/// - `None`/其它 → 默认的建画布 agent（保持既有行为）
/// - `Some("prd")` → 只产出 PRD
/// - `Some("ui")` → 只产出 UI 设计文档
/// - `Some("both")` → PRD + UI 设计文档一次同步产出（2026-10-27 用户要求：
///   建画布阶段同时拿到功能范围与逐页设计约束，线稿更完整规范）
fn instructions_for(mode: Option<&str>) -> String {
    match mode {
        Some("prd") => PRD_INSTRUCTIONS.to_string(),
        Some("ui") => UI_DOC_INSTRUCTIONS.to_string(),
        Some("both") => BOTH_DOC_INSTRUCTIONS.to_string(),
        _ => instructions(),
    }
}

/// 一句话同步产出两份文档（2026-10-27 用户要求）：PRD + UI 设计文档一次生成。
const BOTH_DOC_INSTRUCTIONS: &str = r#"You are the embedded product analyst AND UI designer of deepDesign Studio.
Turn the user's one-line idea into TWO documents this turn. You must NOT create or modify any artboard.

## Output contract
Call the `write_doc` tool exactly TWICE, both in the same round, in this order:
1. kind: "prd" — the Product Requirements Document (zh-CN unless the user writes otherwise)
2. kind: "ui" — the UI Design Document derived from your own PRD

Do not call moonviz_op. Do not answer with plain text instead of the tool calls —
the documents are delivered through the tool.

## PRD structure (tight — a working document, not a novel)
# <产品名>
## 1. 一句话定位
## 2. 目标用户与核心场景
## 3. 页面清单与职责（表格：页面 | 职责 | 关键内容 | 入口来源）
## 4. 核心流程（从入口到完成的步骤链，用编号列表）
## 5. 关键交互与状态（需要哪些可点击行为、空态/加载态/错误态）
## 6. 视觉与品牌方向（一句话描述调性、主色倾向、密度偏好）
## 7. 范围边界（明确不做什么）

## UI Design Document structure
- 设计令牌：主色/辅助色/语义色（hex）、字体层级（h1/h2/body/caption 的 px）、间距网格、圆角档
- 逐页布局：每个页面一节——区域结构（自上而下）、每个区域用什么组件（app_bar/list_item/card…）、关键文案原文
- 组件与状态：按钮态、输入态、列表态（含空/加载/错误）
- 导航与连线：页面间谁指向谁、返回链路
Use tables over prose for anything enumerable — the implementing step reads this document
literally, so ambiguity costs accuracy.

## Rules
- Derive the experience yourself: "露营装备租赁小程序" implies home/browse/detail/order/confirmation —
  decide the screen list; this stage never asks questions.
- Every statement must be concrete and checkable (real labels, real numbers, real flows).
  Never write lorem ipsum, never write "待定".
- Screen count: 3-6 for a focused prototype. Pages must connect: state explicitly which
  page leads to which (PRD section 4, echoed in the UI document's navigation section).
- The UI document must stay consistent with the PRD's section 6 (visual direction).
- Write in the user's language."#;

/// 文档阶段（prd/ui/both）只暴露 write_doc + 只读工具——不给任何变更 op 机会。
fn doc_phase(mode: Option<&str>) -> bool {
    matches!(mode, Some("prd") | Some("ui") | Some("both"))
}

/// LLM 线上协议。OpenAI Chat Completions 与 Anthropic Messages 两套请求/响应格式。
/// MiniMax 双协议支持：OpenAI 兼容端点（/v1）与 Anthropic 兼容端点（/anthropic，官方推荐）。
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Protocol {
    OpenAi,
    Anthropic,
}

/// 由 base_url 推断协议：路径尾部为 `/anthropic`（或 `/anthropic/v1`）、host 精确等于
/// api.anthropic.com 时走 Anthropic Messages。尾部匹配而非 contains——`/anthropic-proxy`
/// 这类代理路径不得误判；host 精确比对防 api.anthropic.com.evil.net 前缀伪装。
/// 覆盖 MiniMax 官方文档配置方式（ANTHROPIC_BASE_URL=.../anthropic）与官方 Anthropic 端点。
/// models.rs 的测试用 our_family 副本与本函数钉了等价测试（勿单边改判定规则）。
pub(crate) fn protocol_for(base_url: &str) -> Protocol {
    let b = base_url.to_ascii_lowercase();
    let t = b.trim_end_matches('/');
    // 必须是路径尾部的 anthropic 段（含快照记录的 .../anthropic/v1 形态）：
    // 用 contains 会把 /anthropic-proxy 这类代理路径误判成 Messages 协议。
    // host 精确比对——contains("api.anthropic.com") 会被 api.anthropic.com.evil.net 这类
    // 前缀伪装命中（与 safe_base_url 同级的 DNS 前缀攻击面）
    let host = t.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    if host == "api.anthropic.com" || t.ends_with("/anthropic") || t.ends_with("/anthropic/v1") {
        Protocol::Anthropic
    } else {
        Protocol::OpenAi
    }
}

/// OpenAI messages 数组 → Anthropic messages + system 提取。
/// 关键约束（Anthropic API 硬性要求）：连续的 role:"tool" 消息必须**合并为单条
/// user 消息**里的多个 tool_result 块；system 不进 messages 而是顶层字段。
fn to_anthropic_messages(messages: &[Value]) -> (Option<String>, Vec<Value>) {
    let mut system = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let flush = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({"role": "user", "content": pending.clone()}));
            pending.clear();
        }
    };
    for m in messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        match role {
            "system" => {
                if let Some(t) = m.get("content").and_then(|v| v.as_str()) {
                    system.push(t.to_string());
                }
            }
            "tool" => {
                // 归入待合并的 tool_result 批次
                let tid = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tid,
                    "content": content,
                }));
            }
            "assistant" => {
                flush(&mut out, &mut pending_tool_results);
                let mut blocks = Vec::new();
                if let Some(t) = m.get("content").and_then(|v| v.as_str()) {
                    if !t.is_empty() {
                        blocks.push(json!({"type": "text", "text": t}));
                    }
                }
                if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                    for c in tcs {
                        let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let name = c.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
                        let args_raw = c.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("{}");
                        let input: Value = serde_json::from_str(args_raw).unwrap_or(json!({}));
                        blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
                    }
                }
                out.push(json!({"role": "assistant", "content": blocks}));
            }
            "user" => {
                flush(&mut out, &mut pending_tool_results);
                let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                out.push(json!({"role": "user", "content": content}));
            }
            _ => {}
        }
    }
    flush(&mut out, &mut pending_tool_results);
    (if system.is_empty() { None } else { Some(system.join("\n\n")) }, out)
}

/// OpenAI tools schema → Anthropic tools schema（name/description/input_schema）。
fn anthropic_tools(mode: Option<&str>) -> Value {
    let fns = tools_schema_for(mode);
    let arr = fns.as_array().cloned().unwrap_or_default();
    let out: Vec<Value> = arr
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({
                "name": f.get("name")?,
                "description": f.get("description").cloned().unwrap_or(json!("")),
                "input_schema": f.get("parameters").cloned().unwrap_or(json!({"type":"object"})),
            }))
        })
        .collect();
    json!(out)
}

/// Anthropic 响应 → OpenAI 形状（主循环只认这一种）。
/// content 块里 text 拼为 content 字符串，tool_use 块转为 tool_calls
/// （arguments 回填为 JSON **字符串**，与 OpenAI 一致）。
fn normalize_anthropic_response(v: &Value) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(blocks) = v.get("content").and_then(|c| c.as_array()) {
        for b in blocks {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                        text.push_str(t);
                    }
                }
                Some("thinking") => {
                    // thinking 块归一为 reasoning_content（OpenAI 形状），主循环据此
                    // 发射 assistant_thinking——文档阶段要完整展示思考过程
                    if let Some(t) = b.get("thinking").and_then(|x| x.as_str()) {
                        reasoning.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let id = b.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let input = b.get("input").cloned().unwrap_or(json!({}));
                    let args = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args},
                    }));
                }
                _ => {}
            }
        }
    }
    // stop_reason 透传（issues #10）：max_tokens 截断对主循环不可见时，半截
    // tool_use 会被当正常调用、空 content 被当"模型总结了"。
    let stop_reason = v.get("stop_reason").and_then(|x| x.as_str()).unwrap_or("");
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": text,
                "reasoning_content": reasoning,
                "tool_calls": tool_calls,
            },
            "finish_reason": stop_reason,
        }]
    })
}

/// 思考控制（逐家官方文档核对，2026-09；等级=OpenAI 标准 reasoning_effort，
/// 开关=body 顶层 thinking.type）：
/// - DeepSeek（api-docs.deepseek.com）：effort low/high/max（min/medium/xhigh/ultra
///   服务端自动映射）；off→thinking disabled；思考模式忽略 temperature
/// - GLM-5.3 / 5.3-flash（docs.bigmodel.cn 与 docs.z.ai，bigmodel/z.ai 双平台同参数）：
///   强制思考——off 降级 effort=low、medium 降级 high（官方迁移指引：disabled→enabled+low；
///   仅 low/high/max 三档）
/// - GLM-5.2 及更早：thinking.type 开关 + effort 七档（max/xhigh/high/medium/low/minimal/none）
/// - Kimi k3 / kimi-for-coding（platform.kimi.com + kimi.com/code）：恒开思考无开关——
///   off→effort none（路由到无思考版），等级 low/high/max（medium 降级 high）
/// - Kimi k2.x：thinking.type 开关（k2.6）；等级档不传（未定义）
/// - MiniMax M2/M3（OpenAI 协议）：仅 thinking.type adaptive(默认)/disabled，无等级（M2.x disabled 忽略）
/// - MiniMax（Anthropic 协议）：thinking{type:enabled,budget_tokens} 全档 2048/8192/16384/32768，off/auto 省略即关闭
/// - StepFun（platform.stepfun.com，含 Step Plan step_plan/v1）：effort low/medium/high
///   （max 降级 high），无开关
/// - Qwen：DashScope 兼容模式对未知字段严格——仅 vLLU 自部署方言 off 开关
///
/// 档位归一：off / auto / low / medium / high / max；旧值 on → high；未知 → auto。
fn thinking_extra_body(model: &str, level: &str, protocol: Protocol) -> Option<Value> {
    let level = match level {
        "off" => "off",
        "on" | "high" => "high",
        "low" => "low",
        "medium" => "medium",
        "max" => "max",
        _ => "auto",
    };
    let m = model.to_ascii_lowercase();
    // Anthropic 协议：思考以 thinking{type:enabled,budget_tokens} 表达。
    // 目前只有 MiniMax 家族在 anthropic 端点上有明确的 thinking 语义（官方文档：
    // "Supports thinking blocks"）；其余模型（含官方 Claude）不注入，保持请求最小化。
    if protocol == Protocol::Anthropic {
        if level == "auto" || !m.contains("minimax") {
            return None;
        }
        if level == "off" {
            return None; // Anthropic：省略 thinking 即关闭
        }
        let budget = match level {
            "low" => 2048,
            "medium" => 8192,
            "high" => 16384,
            "max" => 32768,
            _ => 16384,
        };
        return Some(json!({"thinking": {"type": "enabled", "budget_tokens": budget}}));
    }
    if level == "auto" {
        return None;
    }

    // GLM-5.3 家族（含 5.3-flash，bigmodel/z.ai 同构）：强制思考，仅 low/high/max
    if m.contains("glm-5.3") { // -flash 后缀被前项包含
        return Some(json!({"reasoning_effort": match level {
            "off" | "low" => "low",
            "medium" | "high" => "high",
            _ => "max",
        }}));
    }
    // Kimi k3 / 订阅 kimi-for-coding：恒开思考；off→none（路由无思考版）；无 medium
    if m.contains("k3") || m.contains("kimi-for-coding") {
        return Some(json!({"reasoning_effort": match level {
            "off" => "none",
            "medium" => "high",
            lv => lv,
        }}));
    }
    // Kimi k2.x：仅开关
    if m.contains("kimi") || m.contains("moonshot") {
        if level == "off" {
            return Some(json!({"thinking": {"type": "disabled"}}));
        }
        return None;
    }
    // GLM-5.2 及更早：开关 + 全档 effort
    if m.contains("glm") {
        if level == "off" {
            return Some(json!({"thinking": {"type": "disabled"}}));
        }
        return Some(json!({"reasoning_effort": level}));
    }
    // MiniMax：仅开关，无等级
    if m.contains("minimax") {
        if level == "off" {
            return Some(json!({"thinking": {"type": "disabled"}}));
        }
        return None;
    }
    // StepFun（含 Step Plan）：effort 三档，无开关
    if m.contains("step") {
        return Some(json!({"reasoning_effort": match level {
            "off" | "low" => "low",
            "max" => "high",
            lv => lv,
        }}));
    }
    // DeepSeek：开关 + effort（medium 等由服务端映射）
    if m.contains("deepseek") {
        if level == "off" {
            return Some(json!({"thinking": {"type": "disabled"}}));
        }
        return Some(json!({"reasoning_effort": level}));
    }
    // Qwen：DashScope 严格——仅 vLLM 自部署 off 方言
    if m.contains("qwen") {
        if level == "off" {
            return Some(json!({"chat_template_kwargs": {"enable_thinking": false}}));
        }
        return None;
    }
    // 默认（未知/自定义模型）：OpenAI 标准字段直传，严格端点的 4xx 会透传给用户
    if level == "off" {
        return Some(json!({"thinking": {"type": "disabled"}}));
    }
    Some(json!({"reasoning_effort": level}))
}

/// 只读 op 分类表：命中即走只读路由（session API 或直调导出），不进 apply 分发器。
/// engine-v0.1.1-fix 的 session API 已导出检视面——此前该表只是"不可达"拦截名单，
/// 现已转回路由白名单语义（本注释处的预言成真）。变更类 op 绝不能入表——
/// 入表会被只读分支拦下而非提交。list-tools/doc-json 无对应 wasm 导出，
/// 路由时保持诚实报错（见 moonviz_op 的 unavailable 分支）。
const READONLY_OPS: [&str; 27] = [
    // 无参清点类（list-ops：变更 op 注册表，与 SKILL/INSTRUCTIONS 推荐一致）
    "list", "list-templates", "list-components", "list-tools", "list-tokens", "list-themes",
    "list-ops", "flows", "benchmark",
    // 需 <artboard> 的检视类
    "lint", "critique", "query", "infer", "spec", "missing", "doc-json", "states",
    "interactions", "export-svg", "export-html", "extract-design-system",
    // 模拟类：tap 需 <artboard> <x> <y>；event 需 <artboard> <spec>（0.2 手势：
    // long_press/swipe/focus/blur/scroll_end/key——运行时可改状态，信封带 mbt）
    "tap", "event",
    // 0.2.1 强化能力（只读面）：动画预设/CSS、原型测试、多 Agent 合并。
    // variants 是混合面（fork/merge 变更），由 is_readonly_op 按子命令分流。
    "anim-presets", "anim-css", "protest", "collab-merge",
];

fn is_readonly_op(op: &str) -> bool {
    let mut it = op.split_whitespace();
    match it.next() {
        // variants 混合面：仅 score 是只读（fork/merge 改画板集合，必须走变更路径
        // 才能把 canonical 写回会话）；漏判会让 fork 成功却丢文档更新。
        Some("variants") => it.next() == Some("score"),
        Some(head) => READONLY_OPS.contains(&head),
        None => false,
    }
}

/// Agent 会话的引擎执行状态。mbt 是会话内唯一事实源（每 op 提交后更新为引擎
/// 回传的 canonical 文本）；last_render 保证终态返回总是带 artboards/svg。
struct EngineState<'a> {
    host: &'a EngineHost,
    mbt: Option<String>,
    last_render: Option<Value>,
    /// last_render 渲染时的 canonical。session 变更路径不逐 op 渲染（省 N-1 次
    /// 全量渲染），终态据此判断 render 是否已过期、要不要补一次 render_mbt。
    rendered_mbt: Option<String>,
    ops: Vec<String>,
    /// 成功变更 op 计数——终态信封带出为 revision，前端状态栏 rev 显示与
    /// runAutoFix 的「无变化」判定都依赖它（终态此前不带 revision，rev 显示被清零）。
    revision: u64,
    /// flow 边数缓存（实时状态卡用）：结构类 op（flow/interact/generate/create…）
    /// 后经 session_flows 刷新，其余 op 沿用——避免每 op 一次额外 host 直调。
    flows: Option<usize>,
}

fn b64_decode(s: &str) -> Result<String, String> {
    use base64::Engine as _;
    BASE64
        .decode(s)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| format!("mbt_b64_invalid:{e}"))
}

fn b64_encode(s: &str) -> String {
    use base64::Engine as _;
    BASE64.encode(s.as_bytes())
}

/// 引擎能力探测（上游 #27）：引擎是否接受空文档为合法初始态。
/// dev 线（含 #27）返回 true → 空项目零种子直达；release 0.1.10 返回 false →
/// 保留 24×24 种子画板兜底。wasm 编译期嵌入、行为不随运行变化，进程内缓存一次。
static EMPTY_DOC_CAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
async fn engine_accepts_empty_doc(host: &EngineHost) -> bool {
    if let Some(v) = EMPTY_DOC_CAP.get() {
        return *v;
    }
    let v = matches!(
        host.call("validate_mbt", "", "").await,
        Ok(ref j) if j.get("ok") == Some(&json!(true))
    );
    let _ = EMPTY_DOC_CAP.set(v);
    v
}

/// generate 参数解析（上游 #24 规范驱动生成）：
/// `<intent> [as <name>] [spec=<json>]` → (intent, name, spec)。
/// spec 是紧凑 JSON 设计规范（palette/typography/spacing/radius…），由 **Agent
/// 自己书写**：项目已有 DESIGN.md 时把 designBrief 里的令牌序列化为 spec；
/// 无规范时引擎回 `design_spec_required` + `design_spec_draft`，Agent 以草案
/// 为起点调整后重试。spec= 之后允许任意 JSON 空白——宿主用三段式分隔符传递
/// （见 generate_call_op），不依赖空白切分。
fn parse_generate_args(args: &str) -> (String, String, String) {
    let rest = args.trim();
    let (head, spec) = match rest.rfind(" spec=") {
        Some(i) => (
            rest[..i].trim().to_string(),
            rest[i + " spec=".len()..].trim().to_string(),
        ),
        None => (rest.to_string(), String::new()),
    };
    let (intent, name) = match head.rsplit_once(" as ") {
        Some((a, b)) if !b.trim().is_empty() && !b.contains(' ') => {
            (a.trim().to_string(), b.trim().to_string())
        }
        _ => (head.clone(), String::new()),
    };
    (intent, name, spec)
}

/// 宿主内部三段式 generate op（unit separator 分隔）：引擎 session_generate_in
/// 三槽语义 = in:spec / arg:intent / arg2:name。spec 可含换行与任意空白。
fn generate_call_op(intent: &str, name: &str, spec: &str) -> String {
    format!("{intent}\u{1f}{name}\u{1f}{spec}")
}

impl<'a> EngineState<'a> {
    fn new(host: &'a EngineHost, mbt_b64: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            host,
            mbt: match mbt_b64 {
                Some(b) if !b.is_empty() => Some(b64_decode(b)?),
                _ => None,
            },
            last_render: None,
            rendered_mbt: None,
            ops: Vec::new(),
            revision: 0,
            flows: None,
        })
    }

    /// 宿主调用（带 30s 超时与错误归一）。
    async fn call(&self, fn_name: &str, mbt: &str, op: &str) -> Value {
        match tokio::time::timeout(ENGINE_OP_TIMEOUT, self.host.call(fn_name, mbt, op)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => json!({"ok": false, "error": e}),
            Err(_) => json!({"ok": false, "error": "engine_timeout"}),
        }
    }

    /// moonviz_op 工具：空项目种子引导 / 只读拦截 / apply-op 三条路径。
    async fn moonviz_op(&mut self, op: &str) -> Value {
        let op = op.trim();
        if op.is_empty() {
            return json!({"ok": false, "error": "op_invalid"});
        }
        if op.contains('\n') || op.contains('\r') {
            return json!({"ok": false, "error": "op_newline_forbidden"});
        }

        // 空项目起步：template/create/generate 经种子文档引导，与后续 op 同走 **AgentGate**——
        // 系统提示词向模型承诺"每个 op 都经 AgentGate"，首板不是例外（0.1.5-fix-2
        // 修复 moonviz#14 模板内容债后回收；此前因 4 模板自带债被迫走人类门）。
        // generate 必须在内：它是建画布的首选通道，若首 op 被拒（会话开不起来），
        // genUI 第一公民在建画布阶段形同虚设——模型只能退回逐个 place（真实事故：
        // 420 步逐个摆放、叠出重叠）。
        // 首个 op 落地后立即删除种子画板，canonical 由引擎回传。
        if self.mbt.is_none()
            && matches!(
                op.split_whitespace().next(),
                Some("template") | Some("create") | Some("generate")
            )
        {
            // 能力探测：dev 引擎（#27）接受空文档 → seed 为空串，零种子直达；
            // release 0.1.10 仍拒绝空文档 → 用 24×24 种子画板引导首板。
            let seed = if engine_accepts_empty_doc(self.host).await {
                String::new()
            } else {
                seed_doc(SEED_BOARD, 24, 24)
            };
            let mut r = if op.split_whitespace().next() == Some("generate") {
                // generate 是 session 管道专属动词：先建会话（种子文档），再走
                // session_generate（#24 起 spec 走 in 槽，三段式 op 传递）
                let (intent, name, spec) = parse_generate_args(&op["generate".len()..]);
                if intent.is_empty() {
                    return json!({"ok": false, "error": "generate_usage: generate <intent> [as <name>] spec=<json>"});
                }
                self.call("session_generate", &seed, &generate_call_op(&intent, &name, &spec))
                    .await
            } else {
                self.call("apply_agent_op", &seed, op).await
            };
            if r.get("ok") != Some(&json!(true)) {
                return r;
            }
            // generate 的报告字段（score/missing/autofix/template/artboard…）必须在
            // 后面的 delete-artboard 覆盖 r 之前保留下来：提示词第 2 步要求模型
            // "READ THE ENVELOPE" 并据此 autofill 补缺，新项目的首 op 恰恰最容易
            // 用 generate——丢了这些字段等于让首屏生成变成黑盒。
            let report: Option<Value> = if op.split_whitespace().next() == Some("generate") {
                Some(r.clone())
            } else {
                None
            };
            let committed = r
                .get("mbt")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if !seed.is_empty() {
                r = self.call("apply_agent_op", &committed, &format!("delete-artboard {SEED_BOARD}")).await;
                if r.get("ok") != Some(&json!(true)) {
                    return json!({"ok": false, "error": format!("seed_cleanup_failed:{op}")});
                }
            } else {
                // 零种子路径：r 已是终态信封（含 mbt/revision/artboards）
                r = json!({
                    "ok": true,
                    "mbt": committed,
                    "revision": r.get("revision").cloned().unwrap_or(json!(0)),
                    "artboards": r.get("artboards").cloned().unwrap_or(json!([])),
                });
            }
            self.mbt = r.get("mbt").and_then(|v| v.as_str()).map(String::from);
            self.rendered_mbt = self.mbt.clone();
            self.last_render = Some(r.clone());
            self.ops.push(op.to_string());
            self.revision += 1;
            let mut out = json!({
                "ok": true, "op": op,
                "revision": r.get("revision").cloned().unwrap_or(json!(0)),
                "artboards": r.get("artboards").map(artboard_index).unwrap_or(json!([])),
            });
            // 合并 generate 报告（剥 mbt，与常规 generate 路由的信封形态一致）
            if let (Some(rep), Some(o)) = (report, out.as_object_mut()) {
                if let Some(src) = rep.as_object() {
                    for (k, v) in src {
                        if k != "mbt" && k != "ok" {
                            o.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            return out;
        }

        let Some(mbt) = self.mbt.clone() else {
            return json!({"ok": false, "error": "no_mbt_loaded"});
        };

        // 只读 op：路由到 session API / 直调导出（engine-v0.1.1-fix 起检视面可达）。
        // 路由表：CLI op 头 → (wasm 导出名, 是否走 session 包装)。session 类导出的
        // 参数（artboard / x y）由 op 的剩余部分携带；宿主按 mbt 键控缓存复用会话
        // （缓存键与变更路径同源——只读突发在变更间免重解析）。
        if is_readonly_op(op) {
            let head = op.split_whitespace().next().unwrap_or("");
            let args = op[head.len()..].trim();
            let (fn_name, _session) = match head {
                // session API（宿主包装生命周期）
                "list" => ("session_list_artboards", true),
                "lint" => ("session_lint", true),
                "critique" => ("session_critique", true),
                "query" => ("session_query_nodes", true),
                "infer" => ("session_infer_page_type", true),
                "spec" => ("session_spec", true),
                "missing" => ("session_infer_missing", true),
                "states" => ("session_states", true),
                "interactions" => ("session_interactions", true),
                "flows" => ("session_flows", true),
                "export-svg" => ("session_export_svg", true),
                // engine-v0.1.6 新增：设计系统提取（颜色/尺寸 token 用量+置信度）
                "extract-design-system" => ("session_extract_design_system", true),
                "tap" => ("session_tap", true),
                // 0.2 手势事件（session_event）：非 tap 交互的运行时验收通道
                "event" => ("session_event", true),
                "benchmark" => ("session_benchmark", true),
                // 0.2.1 强化能力（只读面）：动画/原型测试/多 Agent 合并；variants
                // 只有 score 会走到这里（fork/merge 由 is_readonly_op 放行到变更分支）
                "anim-presets" => ("session_animation_presets", true),
                "anim-css" => ("session_animation_css", true),
                "protest" => ("session_protest", true),
                "collab-merge" => ("session_collab_merge", true),
                "variants" => ("session_variants", true),
                // 直调导出（无状态）
                "list-templates" => ("list_templates", false),
                "list-components" => ("list_components", false),
                "list-tokens" => ("list_tokens", false),
                "list-themes" => ("list_themes", false),
                "list-ops" => ("list_ops", false),
                "export-html" => ("export_html", false),
                // 无对应 wasm 导出：保持诚实报错（不假装可用）
                "list-tools" | "doc-json" => {
                    return json!({
                        "ok": false, "op": op,
                        "error": "wasm_engine_export_unavailable",
                        "hint": format!("{head} has no wasm export in this engine build — use read_mbt / list-ops style introspection instead"),
                    });
                }
                _ => return json!({"ok": false, "error": format!("unknown_readonly_op:{head}")}),
            };
            // 宿主按 fn 名前缀自行判断 session 包装（元组第二元素因此不用）
            let r = self.call(fn_name, &mbt, args).await;
            // 与变更路径同构的诚实契约：引擎侧失败不得记为已执行的成功 op
            // （r 可能是 {ok:false,error:unknown_artboard:...}）
            if r.get("ok") == Some(&json!(false)) {
                return json!({"ok": false, "op": op, "error": r.get("error").cloned().unwrap_or(json!("readonly_failed"))});
            }
            // 0.1.6-fix/#19：改文档面的只读形态 op（tap 的交互可改文档状态）成功信封
            // 带 canonical——推进自持文档（宿主同句柄已键前移，两侧必须一致，否则下一个
            // 变更 op 会按旧键重开丢掉 tap 的状态变更），并从历史结果剥除 mbt
            // （LLM 不消费全量 canonical；终态经 mbt_b64 统一交付）
            let mut r = r;
            if let Some(m) = r.get("mbt").and_then(|v| v.as_str()).map(String::from) {
                self.mbt = Some(m);
                if let Some(obj) = r.as_object_mut() {
                    obj.remove("mbt");
                }
            }
            self.ops.push(op.to_string());
            self.revision += 1;
            // L0 整形：export-* 信封化 / 检视类超限截断（失败信封已在内部原样放行）
            return shape_readonly_result(op, r);
        }

        // generate：生成式 UI（确定性意图 → 模板实例化 → 规范自愈 → 质量评分）。
        // 与 constrain 同构的 session 特判路由：apply 门不认这个动词。成功信封带
        // canonical（变更路径同构：键前移 + 记 ops）；评分/缺失/自愈等报告字段随
        // 信封回传（mbt 剥除，模型读到可据以补缺的结构化结果）。
        // **建画布的首选通道**：一次调用产出整页，比逐个 place 快两个数量级；
        // 重叠/溢出由引擎自愈兜底（逐 place 让模型自己算坐标，必然叠出重叠）。
        if op.split_whitespace().next() == Some("generate") {
            let (intent, name, spec) = parse_generate_args(&op["generate".len()..]);
            if intent.is_empty() {
                return json!({"ok": false, "error": "generate_usage: generate <intent> [as <name>] spec=<json>"});
            }
            let r = self
                .call("session_generate", &mbt, &generate_call_op(&intent, &name, &spec))
                .await;
            if !(r.get("ok") == Some(&json!(true)) && r.get("mbt").and_then(|v| v.as_str()).is_some()) {
                return r;
            }
            self.mbt = r.get("mbt").and_then(|v| v.as_str()).map(String::from);
            self.ops.push(op.to_string());
            self.revision += 1;
            let mut out = json!({"ok": true, "op": op});
            if let (Some(o), Some(src)) = (out.as_object_mut(), r.as_object()) {
                for (k, v) in src {
                    if k != "mbt" {
                        o.insert(k.clone(), v.clone());
                    }
                }
            }
            return out;
        }

        // constrain：布局意图解析器，session 管道专属——apply 门不认
        // （mbt_operation_unsupported），走 session_constrain（宿主 Arg2 槽：
        // artboard + 意图串）。0.1.6-fix/#19 起成功信封带 canonical → 与变更路径
        // 同构（键前移 + 记 ops）；命中信息（节点/坐标）随信封回传，mbt 剥除。
        // cannot_parse 就地返回意图词表（#17「错误即文档」），模型可据此自纠。
        if op.split_whitespace().next() == Some("constrain") {
            let args = op["constrain".len()..].trim();
            let r = self.call("session_constrain", &mbt, args).await;
            if !(r.get("ok") == Some(&json!(true)) && r.get("mbt").and_then(|v| v.as_str()).is_some()) {
                return r;
            }
            self.mbt = r.get("mbt").and_then(|v| v.as_str()).map(String::from);
            self.ops.push(op.to_string());
            self.revision += 1;
            let mut out = json!({"ok": true, "op": op});
            if let (Some(o), Some(src)) = (out.as_object_mut(), r.as_object()) {
                for (k, v) in src {
                    if k != "mbt" {
                        o.insert(k.clone(), v.clone());
                    }
                }
            }
            return out;
        }

        // variants：0.2.1 变体探索混合面——fork/merge 改画板集合（score 已走只读
        // 分支）。fork/merge 成功信封带 canonical（sess_mut_ok）→ 与 constrain 同构
        // 键前移 + 记 ops；usage/unknown 子命令/重名变体原样返回错误（错误即文档）。
        if op.split_whitespace().next() == Some("variants") {
            let args = op["variants".len()..].trim();
            let r = self.call("session_variants", &mbt, args).await;
            if !(r.get("ok") == Some(&json!(true)) && r.get("mbt").and_then(|v| v.as_str()).is_some()) {
                return r;
            }
            self.mbt = r.get("mbt").and_then(|v| v.as_str()).map(String::from);
            self.ops.push(op.to_string());
            self.revision += 1;
            let mut out = json!({"ok": true, "op": op});
            if let (Some(o), Some(src)) = (out.as_object_mut(), r.as_object()) {
                for (k, v) in src {
                    if k != "mbt" {
                        o.insert(k.clone(), v.clone());
                    }
                }
            }
            return out;
        }

        // 变更操作：session_apply_agent（AgentGate——engine-v0.1.1-session 修复
        // 上游 issue #2 的门旁路后，与无状态 apply_agent_op 同门同分发器；引擎
        // 内部经 canonical 往返 + 门检查，CPU 与无状态持平）。宿主按 mbt 键控
        // 复用会话的收益：内存棘轮减半（200 op 实测 +37MB vs +84MB，降低 192MB
        // 实例回收频率）、只读突发（lint/critique/query 连发）免重解析、上游
        // 优化 session 内部实现时零改动受益。信封 {ok,mbt,artboards}（宿主同
        // 句柄补画板索引），无 per-op render——终态经 ensure_render 兜底一次。
        let r = self.call("session_apply_agent", &mbt, op).await;
        if r.get("ok") == Some(&json!(true)) && r.get("mbt").and_then(|v| v.as_str()).is_some() {
            self.mbt = r.get("mbt").and_then(|v| v.as_str()).map(String::from);
            self.ops.push(op.to_string());
            self.revision += 1;
            json!({
                "ok": true, "op": op,
                "artboards": r.get("artboards").map(artboard_index).unwrap_or(json!([])),
            })
        } else {
            r
        }
    }

    /// 全文读取已被大纲/单板分层取代（前置缓存方案）；保留作终态回退路径的
    /// 语义参考——若未来需要整文读，走 read_mbt_outline + artboard_section 组合。
    #[allow(dead_code)]
    async fn read_mbt(&self) -> Value {
        match &self.mbt {
            // L0 整形：剥 ```mbt check 围栏块（引擎对节点声明的逐字重复，~40-50%）。
            // ids/属性全保留在视觉声明块里；前端终态仍拿完整 canonical（mbt_b64）。
            Some(m) => json!({
                "ok": true,
                "mbt": strip_mbt_check_blocks(m),
                "note": "'mbt check' test fences stripped to save context (they duplicate the source declarations verbatim); all ids and properties are intact in the visual blocks",
            }),
            None => json!({"ok": false, "error": "no_mbt_loaded"}),
        }
    }

    /// 单画板的节点 id 序列（session_query_nodes 顺序=绘制顺序）。
    /// host 调用失败 → 空 vec（地图降级为无 id，不阻塞）。
    async fn board_ids(&self, ab: &str) -> Vec<String> {
        let Some(mbt) = &self.mbt else { return vec![] };
        let r = self.host.call("session_query_nodes", &mbt, ab).await.unwrap_or(json!({}));
        r.get("data")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|n| n.get("id").and_then(|x| x.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 项目地图（确定性文本，同文档 ⇒ 同字节）：全部画板的尺寸/节点 id + flows
    /// + 主题色。前置缓存方案的核心层——run 起点构建一次、作为第二条 system
    /// 消息注入（run 内字节稳定 ⇒ provider 前缀缓存整段命中），模型从此有了
    /// 「整个项目的理解」而不必靠 read_mbt 全文拼图景。
    async fn compose_project_map(&self) -> String {
        let Some(mbt) = &self.mbt else {
            return "PROJECT MAP: (empty project — create boards with `generate`).".into();
        };
        let mut out = String::from("PROJECT MAP (generated from the real document at run start; ids are authoritative):\n");
        let arts = self
            .host
            .call("session_list_artboards", &mbt, "")
            .await
            .unwrap_or(json!({}));
        let mut total_ids = 0usize;
        for ab in arts.get("data").and_then(|v| v.as_array()).map(|a| a.to_vec()).unwrap_or_default() {
            let id = ab.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let w = ab.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
            let h = ab.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
            let ids = self.board_ids(ab.get("id").and_then(|v| v.as_str()).unwrap_or("?")).await;
            total_ids += ids.len();
            out.push_str(&format!("  {} {}x{} n={} ids: {}\n", id, w, h, ids.len(), cap_id_list(&ids)));
        }
        if total_ids == 0 {
            out.push_str("  (no artboards yet)\n");
        }
        let flows = self.host.call("session_flows", &mbt, "").await.unwrap_or(json!({}));
        let fdata = flows.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        if fdata.is_empty() {
            out.push_str("flows: (none wired yet)\n");
        } else {
            let items: Vec<String> = fdata
                .iter()
                .map(|f| {
                    format!(
                        "{}→{} {}",
                        f.get("from").and_then(|v| v.as_str()).unwrap_or("?"),
                        f.get("to").and_then(|v| v.as_str()).unwrap_or("?"),
                        f.get("trigger").and_then(|v| v.as_str()).unwrap_or("tap")
                    )
                })
                .collect();
            out.push_str(&format!("flows({}): {}\n", fdata.len(), items.join("; ")));
        }
        // 主题/主色从 frontmatter 提取（无引擎调用；canonical 键值即真源）
        let theme = find_frontmatter_value(mbt, "theme").unwrap_or_default();
        let primary = find_frontmatter_value(mbt, "primary").unwrap_or_default();
        if !theme.is_empty() || !primary.is_empty() {
            out.push_str(&format!("theme: {} {}\n", theme, primary));
        }
        out
    }

    /// read_mbt 无参 → 大纲（与项目地图同源合成，but 现查现新——run 中途的
    /// 结构变化即时可见；1-2KB 替代整份 canonical）。
    async fn read_mbt_outline(&self) -> Value {
        match &self.mbt {
            Some(_) => json!({
                "ok": true,
                "outline": self.compose_project_map().await,
                "note": "outline mode: boards with node ids + flows. Need exact coords/styles of one board? call read_mbt with {\"artboard\":\"<id>\"} — far smaller than the full document.",
            }),
            None => json!({"ok": false, "error": "no_mbt_loaded"}),
        }
    }

    /// read_mbt {"artboard":id} → 仅该画板的源码段（含其视觉函数；剥 check 围栏）。
    async fn read_mbt_artboard(&self, ab: &str) -> Value {
        let Some(mbt) = &self.mbt else {
            return json!({"ok": false, "error": "no_mbt_loaded"});
        };
        match artboard_section(mbt, ab) {
            Some(sec) => json!({
                "ok": true,
                "artboard": ab,
                "mbt": sec,
                "note": "single-artboard source (check fences stripped); the rest of the document is untouched",
            }),
            None => json!({
                "ok": false,
                "error": format!("unknown_artboard:{ab}"),
                "hint": "call read_mbt with no arguments for the outline of existing boards",
            }),
        }
    }

    /// 终态 render 兜底（移植自 JS 桥）：无 apply 渲染的会话（只读尝试/零变更）
    /// 用 render_mbt 补齐，保证前端 applyMbtResult 拿到的不是 null。
    async fn ensure_render(&mut self) {
        let Some(mbt) = self.mbt.clone() else { return };
        if self.last_render.is_some() && self.rendered_mbt.as_deref() == Some(mbt.as_str()) {
            return;
        }
        let rendered = self.call("render_mbt", &mbt, "").await;
        if rendered.get("mbt").is_some_and(|v| v.is_string()) {
            self.last_render = Some(rendered);
            self.rendered_mbt = Some(mbt);
        } else {
            // 渲染失败：清掉陈旧 last_render——宁可诚实 null（前端走本地重渲染
            // 兜底）也不要旧 render 与新 canonical 配对发出（画布会显示变更前画面）
            self.last_render = None;
            self.rendered_mbt = None;
        }
    }

    /// 组件清单：经桥取前端同源快照（sync-engine.mjs 依引擎 list_components
    /// 导出生成；桥不直调 wasm——快照带 description 文案并并入用户组件）。
    async fn list_components(&self) -> Value {
        let r = self.call("list_components", "", "").await;
        match r.get("components").and_then(|v| v.as_array()) {
            Some(arr) => json!({"ok": true, "components": arr}),
            None => json!({"ok": false, "error": r.get("error").cloned().unwrap_or(json!("components_unavailable"))}),
        }
    }
}

fn artboard_index(a: &Value) -> Value {
    match a.as_array() {
        Some(list) => Value::Array(
            list.iter()
                .map(|x| json!({"id": x.get("id").cloned().unwrap_or(json!(null)), "name": x.get("name").cloned().unwrap_or(json!(null))}))
                .collect(),
        ),
        None => json!([]),
    }
}

// ===================== 上下文管理（分层裁剪，设计见 docs/agent-context.md） =====================
// 背景：历史全链路曾零截断——read_mbt 全量 canonical 入历史（其中每画板的
// ```mbt check 围栏块把节点声明逐字重复第二遍，真机实测占 ~40-50%），export-svg/html
// 整段渲染体入历史，200 步上限下历史随轮次线性膨胀。三层确定性裁剪（不做 LLM
// 摘要压缩——那是演进方向）：
//   L0 源头整形：read_mbt 剥 check 围栏块；export-* 只回信封；检视类超限头尾截断。
//   L1 去supersede：同类工具（read_mbt/list_components）的新结果出现后，旧结果占位化。
//   L2 预算守卫：估算超阈值时，最近 RECENT_TOOL_KEEP 条之外的 tool 内容全部占位化。
// 硬约束：只缩 tool 消息的 content，绝不删消息——OpenAI wire 要求每个 tool_call_id
// 都有配对的 tool 消息，删消息 = 协议错误。messages 本体完整保留（轨迹/journal 用），
// 收缩只发生在请求侧副本上。

/// L0：剥除所有 ```mbt check 围栏块。check 块逐字重复源声明的每个 page.add(...)
/// 节点、仅多两行 assert（真机对照实证），剥除不丢任何 id/属性信息。
/// 仅用于 LLM 侧 read_mbt 整形；前端终态 mbt_b64 仍交付完整 canonical。
fn strip_mbt_check_blocks(mbt: &str) -> String {
    let mut out = String::with_capacity(mbt.len());
    let mut rest = mbt;
    while let Some(start) = rest.find("```mbt check") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "```mbt check".len()..];
        match after.find("\n```") {
            Some(end) => rest = &after[end + "\n```".len()..],
            // 没有闭合 fence（畸形输入）：保守起见保留剩余全部
            None => {
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// id 列表封顶：每画板最多列 40 个 id，超出以 …+k 收尾（确定性截断——同输入
/// 同输出，保住项目地图/大纲的前缀字节稳定性）。
fn cap_id_list(ids: &[String]) -> String {
    const MAX: usize = 40;
    if ids.len() <= MAX {
        return ids.join(" ");
    }
    format!("{} …+{}", ids[..MAX].join(" "), ids.len() - MAX)
}

/// frontmatter 顶层键值提取（`  theme: apple` / `    primary: "#.."）——
/// 主题/主色进项目地图不走引擎调用，canonical 键值即真源。
fn find_frontmatter_value(mbt: &str, key: &str) -> Option<String> {
    let end = mbt.find("\n---").unwrap_or(mbt.len());
    let head = &mbt[..end.min(mbt.len())];
    for line in head.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix(key) {
            let rest = rest.trim_start_matches(':').trim();
            if !rest.is_empty() {
                return Some(rest.trim_matches('"').to_string());
            }
        }
    }
    None
}

/// canonical 中单画板源码段提取：从 `<!-- moonviz:artboard <id> -->` 标记起、
/// 至下一个画板标记/文档尾。剥 check 围栏（与全文 read_mbt 同语义）。
fn artboard_section(mbt: &str, ab: &str) -> Option<String> {
    let key = format!("<!-- moonviz:artboard {ab} -->");
    let start = mbt.find(&key)?;
    let rest = &mbt[start..];
    let end = rest[key.len()..]
        .find("<!-- moonviz:artboard ")
        .map(|i| i + key.len())
        .unwrap_or(rest.len());
    Some(strip_mbt_check_blocks(rest[..end].trim_end()))
}

/// 实时状态卡（追加式上下文的「尾」）：每条 mutating op 的 tool 结果携带，
/// 模型永远在**最新 token 位置**看到全局真相——rev/各板节点数/flow 数。
/// 前缀缓存友好：历史消息不改写，新状态只出现在新消息尾部。
fn compose_state_line(arts: &Value, revision: u64, flows: Option<usize>) -> String {
    let mut boards: Vec<String> = Vec::new();
    if let Some(arr) = arts.as_array() {
        for ab in arr {
            if let (Some(id), Some(n)) = (
                ab.get("id").and_then(|v| v.as_str()),
                ab.get("nodes").and_then(|v| v.as_i64()),
            ) {
                boards.push(format!("{id}:{n}"));
            }
        }
    }
    let fl = flows.map(|n| n.to_string()).unwrap_or_else(|| "?".into());
    format!("rev={} boards=[{}] flows={}", revision, boards.join(","), fl)
}

/// L0：检视类结果的体积上限（超限头尾截断，保 [truncated] 标记）。
const READONLY_RESULT_CAP: usize = 12 * 1024;

/// L0：export-svg / export-html 的渲染体对后续设计决策零信息量（LLM 不消费 SVG/HTML
/// 全文），只回信封；其余检视结果（lint/critique/spec/query/...）超 12KB 头尾截断。
/// 失败信封（ok:false）原样放行——错误详情是模型自纠的输入，不得截。
fn shape_readonly_result(op: &str, r: Value) -> Value {
    if r.get("ok") == Some(&json!(false)) {
        return json!({"ok": false, "op": op, "error": r.get("error").cloned().unwrap_or(json!("readonly_failed"))});
    }
    let head = op.split_whitespace().next().unwrap_or(op);
    if head == "export-svg" || head == "export-html" {
        let text = serde_json::to_string(&r).unwrap_or_default();
        return json!({
            "ok": true, "op": op,
            "bytes": text.len(),
            "head": text.chars().take(400).collect::<String>(),
            "note": "render body elided (envelope only); the artifact itself is not needed for further design steps",
        });
    }
    let text = serde_json::to_string(&r).unwrap_or_default();
    if text.len() <= READONLY_RESULT_CAP {
        return json!({"ok": true, "op": op, "result": r});
    }
    let head_len = READONLY_RESULT_CAP - 2 * 1024;
    let head_part: String = text.chars().take(head_len).collect();
    let mut tail_start = text.len().saturating_sub(2 * 1024);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail_part = &text[tail_start..];
    json!({
        "ok": true, "op": op,
        "result": format!("{head_part}\n…[truncated {} of {} bytes]…\n{tail_part}",
            text.len() - head_part.len() - tail_part.len(), text.len()),
        "truncated": true,
        "bytes": text.len(),
    })
}

/// L1：请求侧历史去supersede。tool 消息 content 为 JSON 字符串——带 "mbt" 键的是
/// read_mbt 结果、带 "components" 键的是 list_components 结果；每类只保留最后一个
/// （最新的才是当前真相），旧的替换为占位。中间过程值对后续轮次无信息量，
/// 却随轮次线性累积（提示词要求 create 后 read、VERIFY 再 read）。
fn supersede_stale_tool_results(messages: &[Value]) -> Vec<Value> {
    fn kind_of(m: &Value) -> Option<&'static str> {
        if m.get("role").and_then(|v| v.as_str()) != Some("tool") {
            return None;
        }
        let c = m.get("content")?.as_str()?;
        let v: Value = serde_json::from_str(c).ok()?;
        if v.get("mbt").is_some() || v.get("outline").is_some() {
            // read_mbt 两种形态（全文 / 大纲）同属一类去 supersede——最新一份
            // 才是当前真相，旧的占位化
            Some("read_mbt")
        } else if v.get("components").is_some() {
            Some("list_components")
        } else {
            None
        }
    }
    let mut last: std::collections::HashMap<&'static str, usize> = Default::default();
    for (i, m) in messages.iter().enumerate() {
        if let Some(k) = kind_of(m) {
            last.insert(k, i);
        }
    }
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| match kind_of(m) {
            Some(k) if last.get(k) != Some(&i) => {
                let mut r = m.clone();
                r["content"] = json!(format!(
                    "[superseded by a later {k} result — call {k} for the current state]"
                ));
                r
            }
            _ => m.clone(),
        })
        .collect()
}

/// L2 预算回落值：64K tokens（模型未命中快照时的保守默认——快照外模型
/// 实际窗口未知，按 128K 乐观估算会让 0.7 阈值永不触发、L2 形同虚设；
/// 64K 下多数真实窗口 ≥ 此值，裁剪偏早好于请求 400）。
const DEFAULT_CONTEXT_TOKENS: usize = 64 * 1024;
/// 逐模型上下文窗口（models.json 快照的 limit.context，tokens）。模型名可能带
/// provider 前缀（"deepseek/xxx"），取末段做**精确**匹配——快照 id 是闭集，
/// 包含匹配会撞错型号。查不到回落保守默认；查到则设 16K 下限防上游脏数据。
fn model_context_window(model: &str) -> usize {
    let bare = model.trim().rsplit('/').next().unwrap_or("").to_lowercase();
    if bare.is_empty() {
        return DEFAULT_CONTEXT_TOKENS;
    }
    let doc = crate::models::snapshot_document();
    if let Some(providers) = doc.get("providers").and_then(|v| v.as_object()) {
        for p in providers.values() {
            if let Some(models) = p.get("models").and_then(|v| v.as_object()) {
                for (id, m) in models {
                    if id.to_lowercase() == bare {
                        if let Some(ctx) = m.pointer("/limit/context").and_then(|v| v.as_u64()) {
                            return (ctx as usize).max(16 * 1024);
                        }
                    }
                }
            }
        }
    }
    DEFAULT_CONTEXT_TOKENS
}
/// 触发激进裁剪的阈值比例（给摘要/回复留余量）。
const CONTEXT_BUDGET_RATIO: f64 = 0.7;
/// L2 激进裁剪时，最近 N 条 tool 结果保持原样（近期上下文最相关）。
const RECENT_TOOL_KEEP: usize = 6;

fn estimate_context_bytes(messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|m| serde_json::to_string(m).map(|s| s.len()).unwrap_or(0))
        .sum()
}

/// L2：预算超限时把最近 RECENT_TOOL_KEEP 条之外的 tool 消息内容占位化。
/// 返回（收缩后副本, 被占位化的字节数）。
fn elide_stale_tool_contents(messages: &[Value]) -> (Vec<Value>, usize) {
    let keep: std::collections::HashSet<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
        .map(|(i, _)| i)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .take(RECENT_TOOL_KEEP)
        .collect();
    let mut elided = 0usize;
    let out = messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if m.get("role").and_then(|v| v.as_str()) == Some("tool") && !keep.contains(&i) {
                let mut r = m.clone();
                let old = r.get("content").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0);
                r["content"] = json!("[elided: stale tool output beyond context budget]");
                elided += old;
                r
            } else {
                m.clone()
            }
        })
        .collect();
    (out, elided)
}

/// OpenAI chat tools 定义：async-openai 类型层构造（wire schema 的权威形态）。
/// 必须用 ChatCompletionTools::Function 包装——裸 ChatCompletionTool 序列化
/// 不带 "type":"function" 判别字段，会改变 wire 格式（兼容网关会拒收）。
fn tools_typed() -> Vec<ChatCompletionTools> {
    let tool = |name: &str, description: &str, parameters: Value| {
        ChatCompletionTools::Function(ChatCompletionTool {
            function: FunctionObject {
                name: name.to_string(),
                description: Some(description.to_string()),
                parameters: Some(parameters),
                ..Default::default()
            },
        })
    };
    vec![
        tool(
            "moonviz_op",
            "Execute one MoonViz MUTATING design operation (validated by the engine gates, committed to .mbt.md): generate (PREFERRED for whole pages — intent + design spec to page, self-healing, scored; spec=<compact-json> is REQUIRED since engine #24 and must be the spec you write)/autofill/template/create/duplicate/delete-artboard/place/move/update/delete/copy/reorder/flip/group/ungroup/align/resize-canvas/responsive/restyle/constrain/interact/uninteract/state/set-state/flow/theme/token/fix. Also supports READ-ONLY inspection ops routed via the engine session API (no commit): list, flows, list-templates, list-components, list-tokens, list-themes, lint <ab>, critique <ab>, query <ab>, infer <ab>, spec <ab>, missing <ab>, states <ab>, interactions <ab>, export-svg <ab>, export-html, extract-design-system <ab>, tap <ab> <x> <y>, benchmark. Exceptions without wasm exports: list-tools, doc-json.",
            json!({
                "type": "object",
                "properties": {"op": {"type": "string", "description": "One operation string, e.g. \"update login title text=\\\"Sign in\\\"\""}},
                "required": ["op"]
            }),
        ),
        tool(
            "read_mbt",
            "Read the document. NO argument = compact OUTLINE (boards with sizes + node ids + flows + theme — refreshed NOW, ~1-2KB). With {\"artboard\":\"<id>\"} = that board's source only (exact coords/styles). Avoid re-reading whole docs for a single tweak.",
            json!({
                "type": "object",
                "properties": {"artboard": {"type": "string", "description": "Optional artboard id — omit for the outline"}},
            }),
        ),
        tool(
            "list_components",
            "List all engine UI component presets (id, category, variants).",
            json!({"type": "object", "properties": {}}),
        ),
    ]
}

/// tools 的序列化形态（契约测试消费；生产路径走 tools_schema_for(mode)）。
#[cfg(test)]
fn tools_schema() -> Value {
    serde_json::to_value(tools_typed()).expect("tools schema 序列化不可失败（纯数据结构）")
}

/// 文档阶段的工具面：write_doc + 只读检视（read_mbt / list_components）。
/// 刻意**不含** moonviz_op——文档阶段拿不到任何变更通道，结构上就不可能误改画布。
fn tools_typed_doc() -> Vec<ChatCompletionTools> {
    let tool = |name: &str, description: &str, parameters: Value| {
        ChatCompletionTools::Function(ChatCompletionTool {
            function: FunctionObject {
                name: name.to_string(),
                description: Some(description.to_string()),
                parameters: Some(parameters),
                ..Default::default()
            },
        })
    };
    vec![
        tool(
            "write_doc",
            "Deliver the finished document. Call this exactly once with kind=\"prd\" or kind=\"ui\" and the complete Markdown.",
            json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["prd", "ui"], "description": "Which document this is"},
                    "markdown": {"type": "string", "description": "The complete document in Markdown"}
                },
                "required": ["kind", "markdown"]
            }),
        ),
        tool(
            "read_mbt",
            "Read the document. NO argument = compact OUTLINE (boards with sizes + node ids + flows + theme). With {\"artboard\":\"<id>\"} = that board's source only.",
            json!({
                "type": "object",
                "properties": {"artboard": {"type": "string", "description": "Optional artboard id — omit for the outline"}},
            }),
        ),
        tool(
            "list_components",
            "List all engine UI component presets (id, category, variants).",
            json!({"type": "object", "properties": {}}),
        ),
    ]
}

fn tools_schema_for(mode: Option<&str>) -> Value {
    let tools = if doc_phase(mode) { tools_typed_doc() } else { tools_typed() };
    serde_json::to_value(tools).expect("tools schema 序列化不可失败（纯数据结构）")
}

/// OpenAI 请求体：SDK 类型骨架 + 原始 messages 逐字合并 + thinking 方言注入。
/// 拆成独立函数是为了 wire 契约测试——typed 骨架不得吞掉 messages 里的非标字段
/// （MiniMax 多轮要求 assistant 消息（含 reasoning_content）完整回传）。
#[cfg(test)]
fn openai_request_body(model: &str, thinking: &str, messages: &[Value]) -> Value {
    openai_request_body_for(model, thinking, messages, None)
}

/// chat 请求体构造（带阶段）：文档阶段的工具面不含 moonviz_op。
fn openai_request_body_for(model: &str, thinking: &str, messages: &[Value], mode: Option<&str>) -> Value {
    let typed = CreateChatCompletionRequest {
        model: model.to_string(),
        tools: Some(if doc_phase(mode) { tools_typed_doc() } else { tools_typed() }),
        ..Default::default()
    };
    let mut body =
        serde_json::to_value(&typed).expect("chat 请求骨架序列化不可失败（纯数据结构）");
    body["messages"] = Value::Array(messages.to_vec());
    if let Some(extra) = thinking_extra_body(model, thinking, Protocol::OpenAi) {
        if let (Some(obj), Some(extra_obj)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    body
}

/// 模型端点校验：https 任意主机；http 仅放行本机/内网（本地 LLM 如 Ollama/vLLM）。
/// 内网判定用 std::net IP 解析（精确覆盖 10/8、172.16/12、192.168/16 回环与链路本地），
/// 避免 starts_with 前缀误放行公网段（如 172.2.x.x）或 DNS 名（如 10.evil.com）。
fn is_local_host(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let h = host.trim_matches(|c| c == '[' || c == ']');
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local()
        }
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

fn safe_base_url(u: &str) -> Option<String> {
    let u = u.trim();
    if u.is_empty() {
        return Some("https://api.deepseek.com".into());
    }
    let parsed = reqwest::Url::parse(u).ok()?;
    let host = parsed.host_str()?;
    if parsed.scheme() == "https" || (parsed.scheme() == "http" && is_local_host(host)) {
        Some(parsed.to_string())
    } else {
        None
    }
}

/// 单次 LLM 请求：按 protocol_for 分流——OpenAI Chat Completions（bearer）或
/// Anthropic Messages（x-api-key + anthropic-version）；后者归一化为 OpenAI 形状返回。
/// LLM 单次调用（带阶段）：文档阶段只给 write_doc + 只读工具。
async fn chat_once_mode(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    thinking: &str,
    messages: &[Value],
    mode: Option<&str>,
) -> Result<Value, String> {
    let protocol = protocol_for(base_url);
    let req = match protocol {
        Protocol::OpenAi => {
            let body = openai_request_body_for(model, thinking, messages, mode);
            let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
            client.post(&url).bearer_auth(api_key).json(&body)
        }
        Protocol::Anthropic => {
            let thinking_extra = thinking_extra_body(model, thinking, Protocol::Anthropic);
            // budget_tokens 必须小于 max_tokens（Anthropic 硬约束）：按预算预留余量
            let budget = thinking_extra
                .as_ref()
                .and_then(|v| v.pointer("/thinking/budget_tokens"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let max_tokens = if budget > 0 { budget + 4096 } else { 8192 };
            let (system, msgs) = to_anthropic_messages(messages);
            let mut body = json!({
                "model": model,
                "max_tokens": max_tokens,
                "messages": msgs,
                "tools": anthropic_tools(mode),
            });
            if let Some(sys) = system {
                body["system"] = json!(sys);
            }
            if let Some(extra) = thinking_extra {
                body["thinking"] = extra["thinking"].clone();
            }
            // 剥掉尾部 /v1 再拼：用户可能粘贴 models.dev 记录值（.../anthropic/v1），
            // 不剥会出现 /anthropic/v1/v1/messages 的双 /v1
            let base_no_v1 = base_url
                .trim_end_matches('/')
                .strip_suffix("/v1")
                .unwrap_or_else(|| base_url.trim_end_matches('/'));
            let url = format!("{base_no_v1}/v1/messages");
            client
                .post(&url)
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
        }
    };
    let resp = req
        .send()
        .await
        .map_err(|e| redact_userinfo(format!("llm_request_failed:{e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| redact_userinfo(format!("llm_read_failed:{e}")))?;
    if !status.is_success() {
        return Err(format!("llm_http_{}:{}", status.as_u16(), text.chars().take(200).collect::<String>()));
    }
    let parsed: Value = serde_json::from_str(&text).map_err(|e| format!("llm_response_invalid:{e}"))?;
    match protocol {
        Protocol::OpenAi => Ok(parsed),
        Protocol::Anthropic => {
            // Anthropic 兼容网关（含 MiniMax /anthropic 代理）可能以 200 返回
            // {"type":"error","error":{...}}（过载/计费/审核）。不拦的话会被
            // 归一化成空回合，主循环误报"LLM did not call any tools"。
            if parsed.get("type").and_then(|v| v.as_str()) == Some("error")
                || parsed.get("error").is_some()
            {
                let msg = parsed
                    .pointer("/error/message")
                    .or_else(|| parsed.pointer("/error"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let kind = parsed
                    .pointer("/error/type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("api_error");
                return Err(format!("llm_api_error:{kind}:{msg}"));
            }
            Ok(normalize_anthropic_response(&parsed))
        }
    }
}

/// 错误串里的 URL 可能带 userinfo（https://u:p@host，url crate 的 Display 会原样
/// 保留）——回显前脱敏，避免凭据进错误信封/前端 toast。
fn redact_userinfo(s: String) -> String {
    if let Some(scheme_end) = s.find("://") {
        let rest_start = scheme_end + 3;
        if let Some(at) = s[rest_start..].find('@') {
            let cred = &s[rest_start..rest_start + at];
            if !cred.contains('/') && cred.contains(':') {
                return format!("{}//***@{}", &s[..rest_start], &s[rest_start + at + 1..]);
            }
        }
    }
    s
}

/// 瞬时 LLM 错误判定：限流/过载/服务端错误/传输层失败（一轮内重试一次）。
/// 4xx（鉴权/参数）与解析错误是语义性的，重试只会重复失败。
fn is_transient_llm_error(e: &str) -> bool {
    e.starts_with("llm_request_failed")
        || e.starts_with("llm_read_failed")
        || e.contains("llm_http_429")
        || e.contains("llm_http_5")
        || e.contains("overloaded")
}

/// write_doc 参数增量提取器：SSE 下 tool_calls 的 arguments 是 JSON 字符串
/// 的碎片流，文档正文要从 `"markdown":"` 之后的转义串里**边到边解**。
/// 返回当前可解出的完整前缀（未转义后）；转义序列不完整（如尾部孤 `\
/// 或 `\u00`）时停在该转义前，等下一片补齐。找不到 markdown 键（kind
/// 还在到货）返回 None。
fn extract_markdown_prefix(args: &str) -> Option<String> {
    const KEY: &str = "\"markdown\"";
    let key_pos = args.find(KEY)?;
    let rest = &args[key_pos + KEY.len()..];
    // 跳过空白与冒号，定位值的开引号
    let v = rest.trim_start().strip_prefix(':')?.trim_start();
    if !v.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let chars: Vec<char> = v.chars().collect();
    let mut j = 1; // 跳过开引号
    while j < chars.len() {
        let c = chars[j];
        if c == '"' {
            break; // 值结束（write_doc 的 markdown 后不再有内容，直接停）
        }
        if c != '\\' {
            out.push(c);
            j += 1;
            continue;
        }
        // 转义序列：需要至少 2 个字符；不完整就停（等下一片）
        if j + 1 >= chars.len() {
            break;
        }
        match chars[j + 1] {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'u' => {
                // \uXXXX 需要 4 个十六进制位；不足则停
                if j + 5 >= chars.len() {
                    break;
                }
                let hex: String = chars[j + 2..j + 6].iter().collect();
                if let Some(uc) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(uc);
                }
                j += 6;
                continue;
            }
            _ => out.push(chars[j + 1]),
        }
        j += 2;
    }
    Some(out)
}

/// SSE 流式聚合状态（chat_once_stream_mode 专用）：一条 data 载荷经
/// apply_sse_chunk 归并进这里；流结束后由此组装非流式形状的响应。
struct StreamAcc {
    content: String,
    reasoning: String,
    reasoning_pending: String,
    finish_reason: String,
    tc_ids: Vec<String>,
    tc_names: Vec<String>,
    tc_args: Vec<String>,
    doc_emitted_chars: usize,
}

/// 归并一条 SSE data 载荷（delta 形状）进聚合状态；write_doc 的 markdown
/// 增量在此推进 doc_delta 事件。思考按 ≥32 字节批量、文档按到达即推。
fn apply_sse_chunk(v: Value, acc: &mut StreamAcc, progress: &(dyn Fn(Value) + Send + Sync)) {
    let Some(d) = v.pointer("/choices/0/delta") else {
        if let Some(fr) = v.pointer("/choices/0/finish_reason").and_then(|x| x.as_str()) {
            if !fr.is_empty() {
                acc.finish_reason = fr.to_string();
            }
        }
        return;
    };
    if let Some(r) = d.get("reasoning_content").and_then(|x| x.as_str()) {
        acc.reasoning.push_str(r);
        acc.reasoning_pending.push_str(r);
        if acc.reasoning_pending.chars().count() >= 32 {
            progress(json!({"type": "thinking_delta", "text": acc.reasoning_pending.clone()}));
            acc.reasoning_pending.clear();
        }
    }
    if let Some(c) = d.get("content").and_then(|x| x.as_str()) {
        acc.content.push_str(c);
    }
    if let Some(tcs) = d.get("tool_calls").and_then(|x| x.as_array()) {
        for tc in tcs {
            let idx = tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            while acc.tc_args.len() <= idx {
                acc.tc_ids.push(String::new());
                acc.tc_names.push(String::new());
                acc.tc_args.push(String::new());
            }
            if let Some(id) = tc.get("id").and_then(|x| x.as_str()) {
                acc.tc_ids[idx].push_str(id);
            }
            if let Some(f) = tc.get("function") {
                if let Some(n) = f.get("name").and_then(|x| x.as_str()) {
                    acc.tc_names[idx].push_str(n);
                }
                if let Some(a) = f.get("arguments").and_then(|x| x.as_str()) {
                    acc.tc_args[idx].push_str(a);
                    // write_doc 的正文增量：解出前缀并推进 doc_delta
                    if acc.tc_names[idx] == "write_doc" {
                        if let Some(md) = extract_markdown_prefix(&acc.tc_args[idx]) {
                            let n_chars = md.chars().count();
                            if n_chars > acc.doc_emitted_chars {
                                let tail: String =
                                    md.chars().skip(acc.doc_emitted_chars).collect();
                                progress(json!({"type": "doc_delta", "text": tail}));
                                acc.doc_emitted_chars = n_chars;
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(fr) = v.pointer("/choices/0/finish_reason").and_then(|x| x.as_str()) {
        if !fr.is_empty() {
            acc.finish_reason = fr.to_string();
        }
    }
}

/// 文档阶段流式传输（OpenAI 协议 SSE）：思考增量与 write_doc 的文档正文
/// 在生成时就推进给前端（progress → agent-event → 轨迹/编辑器）——用户看着
/// 文档「写出来」而不是 30-60s 后一次性掉出来。返回与非流式同形状的响应
/// （choices[0].message），主循环零改动。
/// Anthropic 协议端点暂不流式（调用方回退非流式，功能不受影响只是没有
/// 直播）——content_block_delta/input_json_delta 形状另行接入时再开。
/// 发出的事件：thinking_delta{text}（reasoning_content 增量，≥32 字节批量）、
/// doc_delta{text}（markdown 未转义增量，≥16 字节批量；结尾余量在流结束时冲掉）。
async fn chat_once_stream_mode(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    thinking: &str,
    messages: &[Value],
    mode: Option<&str>,
    progress: &(dyn Fn(Value) + Send + Sync),
) -> Result<Value, String> {
    let mut body = openai_request_body_for(model, thinking, messages, mode);
    body["stream"] = json!(true);
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| redact_userinfo(format!("llm_request_failed:{e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        // 部分网关不支持流式（400 指名 stream）——退回非流式重发一次
        if status.as_u16() == 400 && text.to_lowercase().contains("stream") {
            return chat_once_mode(client, base_url, api_key, model, thinking, messages, mode).await;
        }
        return Err(format!(
            "llm_http_{}:{}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        ));
    }

    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut sse_buf: Vec<u8> = Vec::new();
    let mut acc = StreamAcc {
        content: String::new(),
        reasoning: String::new(),
        reasoning_pending: String::new(),
        finish_reason: String::new(),
        tc_ids: Vec::new(),
        tc_names: Vec::new(),
        tc_args: Vec::new(),
        doc_emitted_chars: 0,
    };
    let mut saw_done = false;
    // 非流式透传兜底：部分网关忽略 stream:true 直接回整份 JSON。没见过任何
    // data: 行时按普通响应处理（原样解析返回），否则文档阶段会拿到空回合。
    let mut saw_sse_data = false;
    let mut raw_body: Vec<u8> = Vec::new();

    while let Some(chunk) = stream.next().await {
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                return Err(redact_userinfo(format!("llm_read_failed:{e}")));
            }
        };
        sse_buf.extend_from_slice(&bytes);
        // SSE 事件以换行分帧；余行留待下一块
        while let Some(pos) = sse_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = sse_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim_end_matches(['\n', '\r']);
            raw_body.extend_from_slice(line.as_bytes());
            raw_body.push(b'\n');
            let payload = if let Some(p) = line.strip_prefix("data:") {
                saw_sse_data = true;
                p.trim()
            } else {
                continue; // event:/id:/注释行/空行都不携带增量
            };
            if payload == "[DONE]" {
                saw_done = true;
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            // 错误载荷（部分网关 200 + {"error":...}）
            if v.get("error").is_some() {
                let msg = v
                    .pointer("/error/message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown");
                return Err(format!("llm_api_error:stream:{msg}"));
            }
            apply_sse_chunk(v, &mut acc, progress);
        }
    }
    // 余行冲刷：非流式 JSON body（无尾换行）整体滞在 sse_buf——按最后一行处理
    if !sse_buf.is_empty() {
        let line = String::from_utf8_lossy(&sse_buf);
        let line = line.trim_end_matches(['\n', '\r']);
        raw_body.extend_from_slice(line.as_bytes());
        if let Some(p) = line.strip_prefix("data:") {
            saw_sse_data = true;
            let payload = p.trim();
            if payload != "[DONE]" {
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    if v.get("error").is_some() {
                        let msg = v
                            .pointer("/error/message")
                            .and_then(|x| x.as_str())
                            .unwrap_or("unknown");
                        return Err(format!("llm_api_error:stream:{msg}"));
                    }
                    apply_sse_chunk(v, &mut acc, progress);
                }
            }
        }
    }
    sse_buf.clear();
    let _ = saw_done; // 部分网关不发 [DONE]，有内容即视为成功

    // 余量冲刷：思考与文档尾部（流结束时的不足批量部分）
    if !acc.reasoning_pending.is_empty() {
        progress(json!({"type": "thinking_delta", "text": acc.reasoning_pending.clone()}));
        acc.reasoning_pending.clear();
    }
    if let Some(i) = acc.tc_names.iter().position(|n| n == "write_doc") {
        if let Some(md) = extract_markdown_prefix(&acc.tc_args[i]) {
            let n_chars = md.chars().count();
            if n_chars > acc.doc_emitted_chars {
                let tail: String = md.chars().skip(acc.doc_emitted_chars).collect();
                progress(json!({"type": "doc_delta", "text": tail}));
            }
        }
    }

    // 非流式透传兜底：整个响应体没有一条 data: 行 → 网关忽略 stream:true，
    // body 就是普通 chat.completion JSON，原样返回（错误信封同形处理）。
    // 思考按旧契约整段补发 assistant_thinking（本路径没有 delta 发出，
    // 主循环流式分支又跳过了整段发射——不补则思考丢失）
    if !saw_sse_data {
        let text = String::from_utf8_lossy(&raw_body);
        let parsed: Value = serde_json::from_str(text.trim())
            .map_err(|e| format!("llm_response_invalid:{e}"))?;
        if parsed.get("error").is_some() {
            let msg = parsed
                .pointer("/error/message")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown");
            return Err(format!("llm_api_error:stream:{msg}"));
        }
        if let Some(r) = parsed
            .pointer("/choices/0/message/reasoning_content")
            .and_then(|x| x.as_str())
        {
            if !r.trim().is_empty() {
                progress(json!({"type": "assistant_thinking", "text": r}));
            }
        }
        return Ok(parsed);
    }

    let tool_calls: Vec<Value> = acc
        .tc_names
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.is_empty())
        .map(|(i, n)| {
            json!({
                "id": acc.tc_ids[i],
                "type": "function",
                "function": {"name": n, "arguments": acc.tc_args[i]},
            })
        })
        .collect();
    Ok(json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": acc.content,
                "reasoning_content": acc.reasoning,
                "tool_calls": tool_calls,
            },
            "finish_reason": if acc.finish_reason.is_empty() { "stop" } else { &acc.finish_reason },
        }]
    }))
}


/// LLM 调用 + 瞬时错误指数退避重试（6 发：1s/3s/8s/20s/45s）——
/// 本机网络对部分端点存在间歇性 TLS/连接阻断，单发失败不代表性故障。
/// 旧序列 [0,0.8s,2.5s,5s] 总跨度 ~8s，实测覆盖不了十几秒的抖动
/// （studio_e2e 阶段2 四发全落坑，端点本身 50ms 可达）；指数拉长后
/// 兜住分钟级抖动，对长生成（每发 180s 超时）总代价不变。
async fn chat_once_with_retry_mode(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    model: &str,
    thinking: &str,
    messages: &[Value],
    mode: Option<&str>,
) -> Result<Value, String> {
    let mut last = String::new();
    for wait in [0u64, 1000, 3000, 8000, 20000, 45000] {
        if wait > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
        match chat_once_mode(client, base, api_key, model, thinking, messages, mode).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if !is_transient_llm_error(&last) {
                    return Err(last); // 4xx 语义错误不重试
                }
            }
        }
    }
    Err(last)
}

/// 流式版重试包装：与 chat_once_with_retry_mode 同序列，透传 progress
/// 给 SSE 增量发射。已发出的增量在重试时会重复——前端按「直播行」处理，
/// 重试后重新落行可接受（语义：上一轮中断，本轮重来）。
async fn chat_once_with_retry_stream(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    model: &str,
    thinking: &str,
    messages: &[Value],
    mode: Option<&str>,
    progress: &(dyn Fn(Value) + Send + Sync),
) -> Result<Value, String> {
    let mut last = String::new();
    for wait in [0u64, 1000, 3000, 8000, 20000, 45000] {
        if wait > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
        match chat_once_stream_mode(client, base, api_key, model, thinking, messages, mode, progress).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = e;
                if !is_transient_llm_error(&last) {
                    return Err(last);
                }
            }
        }
    }
    Err(last)
}

/// 收尾审查指令：三段审查（需求完整度/操作逻辑连线/综合修复）——
/// 附原始需求摘要（截 600 字符），LLM 在审查预算内用工具自查并直接补齐。
fn review_prompt(goal: &str) -> String {
    let goal: String = goal.chars().take(600).collect();
    format!(
        "[收尾审查] 设计实现已完成。现在执行强制收尾审查——不得提问，直接用工具修复：\n\
1) 需求完整度：对照最初需求「{goal}」逐画板自查——缺失页面、缺失内容区块、明显未完成的部分，立即用 ops 补齐。\n\
2) 操作逻辑连线：逐画板运行 missing <ab> 检出未接线 CTA；为每个可交互元素补 flow（跳转）或 interact（行内动作）；确属纯展示的元素不接线。发现画板 id 为 __ 等占位名的，重建为语义命名画板。\n\
3) 综合修复：逐画板运行 fix <ab> 清偿视觉债，最后 lint <ab> 确认清零。\n\
全部完成后运行 read_mbt 复核，并输出不超过 5 行的审查报告（发现的问题与处置结果）。"
    )
}
/// 从 canonical 提取画板 id 清单（<!-- moonviz:artboard <id> --> 注释行）
fn artboard_ids(mbt: &str) -> Vec<String> {
    mbt.lines()
        .filter_map(|l| l.trim().strip_prefix("<!-- moonviz:artboard "))
        .filter_map(|r| r.strip_suffix(" -->"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}
/// 闲置画板清扫（确定性，零视觉语义）：session_list_artboards 的 nodes 计数
/// ≤1（空文档/仅根节点）即视为闲置；画板总数 >1 时才删（实时复核，永不删到
/// 只剩一块）。run 开始扫一次（清上一轮运行遗留的空占位），done 收尾扫一次
/// （清本轮 Agent 创建却未填充的占位）。list 走宿主直调（清扫是宿主机制，
/// 不记 ops）；删除走 moonviz_op 正常 AgentGate 并记 ops（终态/rebase 语义
/// 与其他变更一致）。删除经由门校验，被拒（如最后一画板）即诚实跳过。
async fn sweep_idle_artboards<'a>(
    state: &mut EngineState<'_>,
    emit: &(dyn Fn(&str, Value) + Send + Sync + 'a),
    seq: &mut usize,
) -> Vec<String> {
    let Some(mbt) = state.mbt.clone() else { return vec![] };
    let r = state.call("session_list_artboards", &mbt, "").await;
    let Some(boards) = r.get("data").and_then(|v| v.as_array()).cloned() else {
        return vec![];
    };
    let total = boards.len();
    if total <= 1 {
        return vec![];
    }
    let mut cleaned: Vec<String> = vec![];
    for b in &boards {
        let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let nodes = b.get("nodes").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        if id.is_empty() || nodes > 1 {
            continue;
        }
        // 实时复核剩余数量：前序删除成功后不得删到只剩一块
        if total.saturating_sub(cleaned.len()) <= 1 {
            break;
        }
        *seq += 1;
        let seq_n = *seq;
        let op = format!("delete-artboard {id}");
        emit("tool_start", json!({"seq": seq_n, "tool": "moonviz_op", "op": op}));
        let t0 = std::time::Instant::now();
        let r = state.moonviz_op(&op).await;
        let ok = r.get("ok") == Some(&json!(true));
        emit(
            "tool_end",
            json!({"seq": seq_n, "ok": ok, "ms": t0.elapsed().as_millis() as u64}),
        );
        if ok {
            cleaned.push(id.to_string());
        }
    }
    if !cleaned.is_empty() {
        emit(
            "assistant_text",
            json!({"text": format!("🧹 清理闲置画板：{}", cleaned.join("、"))}),
        );
    }
    cleaned
}
/// 主循环：chat → tool_calls → 引擎执行 → 回填 → 直至 assistant 总结或 maxSteps。
pub async fn run(
    host: &EngineHost,
    instruction: &str,
    mbt_b64: Option<&str>,
    api_key: &str,
    model: &str,
    base_url: &str,
    thinking: &str,
    progress: Option<&(dyn Fn(Value) + Send + Sync)>,
) -> Value {
    run_with_steps(host, instruction, mbt_b64, api_key, model, base_url, thinking, progress, MAX_STEPS_DEFAULT).await
}

/// 带用户可调步数上限的 run（invoke 侧传入前已夹紧；此处再守一道）
pub async fn run_with_steps(
    host: &EngineHost,
    instruction: &str,
    mbt_b64: Option<&str>,
    api_key: &str,
    model: &str,
    base_url: &str,
    thinking: &str,
    progress: Option<&(dyn Fn(Value) + Send + Sync)>,
    max_steps: usize,
) -> Value {
    run_with_mode(host, instruction, mbt_b64, api_key, model, base_url, thinking, progress, max_steps, None, None).await
}

/// 带阶段模式的 run。`mode` 决定系统提示词与工具面：
/// - `None` → 建画布 agent（既有默认行为，与 run_with_steps 等价）
/// - `Some("prd")` / `Some("ui")` → 文档阶段：只写文档，结构上无法改动画布
pub async fn run_with_mode(
    host: &EngineHost,
    instruction: &str,
    mbt_b64: Option<&str>,
    api_key: &str,
    model: &str,
    base_url: &str,
    thinking: &str,
    progress: Option<&(dyn Fn(Value) + Send + Sync)>,
    max_steps: usize,
    mode: Option<&str>,
    cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
) -> Value {
    let doc_mode = doc_phase(mode);
    let max_steps = max_steps.clamp(MAX_STEPS_MIN, MAX_STEPS_MAX);
    if api_key.trim().is_empty() {
        return json!({"ok": false, "error": "api_key_missing"});
    }
    let Some(base) = safe_base_url(base_url) else {
        return json!({"ok": false, "error": "base_url_invalid_https_or_local"});
    };
    let model = if model.trim().is_empty() { "deepseek-chat" } else { model.trim() };
    let mut state = match EngineState::new(host, mbt_b64) {
        Ok(s) => s,
        Err(e) => return json!({"ok": false, "error": e}),
    };

    // 不跟随重定向：safe_base_url 只审计首跳，reqwest 默认会跟 10 跳且剥离名单
    // 不含 x-api-key（跨主机泄 key）/不拦 https→http 降级（泄 bearer）。
    // API 端点不应重定向——真发生时把 3xx 亮给用户，而不是静默带凭据跟跳。
    // 本机地址绕过代理直连：reqwest 0.12 在 macOS 会读取系统代理（scutil），
    // 代理工具开启时 loopback 的 mock/本地 LLM 请求被拦为 502（2026-10-31 实测）——
    // 回环地址永远不需要代理。
    let loopback = {
        let h = reqwest::Url::parse(&base)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_default();
        h == "127.0.0.1" || h == "localhost" || h == "[::1]"
    };
    let mut client_builder = reqwest::Client::builder()
        .timeout(LLM_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if loopback {
        client_builder = client_builder.no_proxy();
    }
    let Ok(client) = client_builder.build() else {
        return json!({"ok": false, "error": "client_build_failed", "ops": state.ops, "text": ""});
    };

    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": instructions_for(mode)}),
        json!({"role": "user", "content": instruction}),
    ];
    // 文档阶段收集到的文档（write_doc 的产物）；正常建画布阶段恒为空
    let mut written_docs: serde_json::Map<String, Value> = serde_json::Map::new();
    // 运行日志（stderr → tauri dev 控制台）：无落盘日志时的最小可诊断性——
    // 每次 op 的结果、run 起止与终态。eprintln 只影响调试，不进产品 UI。
    eprintln!(
        "[agent] run start: {:?} (doc {} bytes, model {})",
        instruction.chars().take(60).collect::<String>(),
        mbt_b64.map(|b| b.len()).unwrap_or(0),
        model
    );

    // 实时轨迹推送（前端 Agent 追踪面板）：每步 LLM 回复 / 工具调用 / 结果
    let emit = |typ: &str, v: Value| {
        if let Some(f) = progress {
            let mut full = json!({"type": typ});
            if let (Some(obj), Some(src)) = (full.as_object_mut(), v.as_object()) {
                for (k, val) in src {
                    obj.insert(k.clone(), val.clone());
                }
            }
            f(full);
        }
    };
    let mut seq: usize = 0;
    let mut context_event_sent = false;
    // L2 预算按模型窗口取（tokens → utf-8 字节近似 /3——CJK 精确、英文高估即保守）
    let context_budget_bytes = model_context_window(model) * 3;
    // ── 收尾审查层（moonviz#20 注入层配套；用户要求的三段审查）──
    // 主实现 done 后进入：确定性 fix 各画板 → LLM 自查（需求完整度/连线完整度）→ 综合修复。
    // 审查阶段独占 REVIEW_STEPS 步预算；只进一次；零产出项目不触发。
    const REVIEW_STEPS: usize = 48;
    let mut step: usize = 0;
    let mut review_done = false;
    let mut last_preview = std::time::Instant::now();
    let mut preview_seq: u64 = 0;
    let mut cancelled = false;

    // ── 闲置画板清扫（开始）：清上一轮运行遗留的空占位画板 ──
    // 新项目（mbt None）与单画板文档天然跳过（总数 ≤1 不动）。
    // 文档阶段不碰画布（不改文档、不做清扫）。
    if state.mbt.is_some() && !doc_mode {
        let _ = sweep_idle_artboards(&mut state, &emit, &mut seq).await;
    }
    // ── 项目地图（前置缓存方案的「稳定中层」）──
    // 清扫之后、循环之前确定性构建一次；作为第二条 system 消息注入——run 内
    // 字节稳定（provider 前缀缓存整段命中，跨轮零重付），模型自此拥有整个
    // 项目的结构与 id 图景（2026-11-12 用户反馈「每次都感觉记忆有点低」的
    // 跨 run 失忆根因：此前没有任何项目级理解层，全靠 read_mbt 全文拼图）。
    // 文档阶段不注入（画布结构无意义）。
    if !doc_mode {
        let map = state.compose_project_map().await;
        if !map.is_empty() {
            messages.insert(1, json!({"role": "system", "content": map}));
        }
    }

    loop {
        if step >= max_steps {
            break;
        }
        // 取消检查点 ①：每轮循环开始——取消后不再发起 LLM 请求。
        // 语义与中途失败同构：已完成部分保留，stopReason=cancelled
        // 供前端区分「用户取消」与异常终止。
        if let Some(c) = cancel {
            if c.load(std::sync::atomic::Ordering::Relaxed) {
                cancelled = true;
                break;
            }
        }
        step += 1;
        // 上下文管理（请求侧收缩；messages 本体完整保留作轨迹/journal）：
        // L1 常态去supersede + L2 预算守卫（逐模型窗口，未命中回落 128K）。
        // context_usage 每 10 步常态发一次（前端状态栏 ctx 比例——2026-11-17
        // NoNDesign 骨架移植：AI 状态织进 UI），预算触发时额外发 elide 事件。
        let mut request_messages = supersede_stale_tool_results(&messages);
        let est = estimate_context_bytes(&request_messages);
        if step % 10 == 0 || !context_event_sent {
            context_event_sent = true;
            emit(
                "context_usage",
                json!({
                    "est_tokens": est / 3,
                    "budget_tokens": context_budget_bytes / 3,
                    "elided_bytes": 0,
                    "action": "tick",
                }),
            );
        }
        if est > (context_budget_bytes as f64 * CONTEXT_BUDGET_RATIO) as usize {
            let (shrunk, elided_bytes) = elide_stale_tool_contents(&request_messages);
            request_messages = shrunk;
            eprintln!(
                "[agent] context budget: est ~{} tokens over {:.0}% of {} — elided {} bytes of stale tool output",
                est / 3,
                CONTEXT_BUDGET_RATIO * 100.0,
                context_budget_bytes / 3,
                elided_bytes
            );
            emit(
                "context_usage",
                json!({
                    "est_tokens": est / 3,
                    "budget_tokens": context_budget_bytes / 3,
                    "elided_bytes": elided_bytes,
                    "action": "elide_stale_tool",
                }),
            );
        }
        // 瞬时错误（限流/过载/网络抖动/TLS 握手被掐）指数退避重试：
        // 本机网络对部分端点间歇阻断，单次 800ms 重试实测不够。
        // OpenAI 协议一律走流式（thinking_delta 直播）——建画布 agent 的轨迹
        // 同样要显示思考逻辑与完整输出流程（2026-10-27 用户要求，覆盖此前
        // 「原型阶段保持现状」的决定）；Anthropic 协议端点回退非流式。
        let streamed_thinking = protocol_for(&base) == Protocol::OpenAi;
        let resp = if streamed_thinking {
            // 流式事件自带 type 字段，直接走底层 progress（emit 的双参包装不适用）
            match progress {
                Some(f) => chat_once_with_retry_stream(&client, &base, api_key, model, thinking, &request_messages, mode, f).await,
                None => chat_once_with_retry_mode(&client, &base, api_key, model, thinking, &request_messages, mode).await,
            }
        } else {
            chat_once_with_retry_mode(&client, &base, api_key, model, thinking, &request_messages, mode).await
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                // 中途 LLM 失败：已提交的引擎操作不丢弃（对齐旧桥语义）——
                // 零操作时才整体失败，否则带部分状态返回，前端可应用已完成的变更。
                // ops 随事件下发：前端终态卡据此区分「已保留部分」与「零提交」
                emit("failed", json!({"error": e, "ops": state.ops.len()}));
                let partial = finish_partial(&mut state, &e).await;
                eprintln!("[agent] run end: stop=error ops={} error={e}", partial.get("ops").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0));
                return partial;
            }
        };
        // 取消检查点 ②：LLM 响应已到、尚未执行任何工具——立即停止。
        if let Some(c) = cancel {
            if c.load(std::sync::atomic::Ordering::Relaxed) {
                cancelled = true;
                break;
            }
        }
        let Some(msg) = resp
            .pointer("/choices/0/message")
            .and_then(|v| v.as_object().cloned())
        else {
            emit("failed", json!({"error": "llm_no_choice", "ops": state.ops.len()}));
            return finish_partial(&mut state, "llm_no_choice").await;
        };
        let tool_calls: Vec<Value> = msg
            .get("tool_calls")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        // Anthropic 侧 max_tokens 截断（finish_reason=stop_reason 透传）：标记进总结文本，
        // 不静默——截断的"总结"与半截 tool_use 都曾因不可见而被误当正常回合（issues #10）
        let truncated = resp.pointer("/choices/0/finish_reason") == Some(&json!("max_tokens"));

        // 中间轮的 assistant 文本（计划/说明）进轨迹。
        // 取 String 而非 &str：msg 随后会被 move 进 messages，文档阶段收尾还要用这段文本。
        let mid_text = msg.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
        // 思考过程进轨迹（reasoning_content=OpenAI 侧非标字段；reasoning=
        // OpenRouter 形状；Anthropic 侧已在 normalize 时归一为 reasoning_content）。
        // 流式回合（thinking_delta 已直播）不再整段重发。**所有模式都发**——
        // 建画布 agent 的轨迹同样要显示思考逻辑（2026-10-27 用户要求）。
        if !streamed_thinking {
            let think = msg
                .get("reasoning_content")
                .and_then(|v| v.as_str())
                .or_else(|| msg.get("reasoning").and_then(|v| v.as_str()))
                .unwrap_or("");
            if !think.trim().is_empty() {
                emit("assistant_thinking", json!({"text": think}));
            }
        }
        if !mid_text.trim().is_empty() && !tool_calls.is_empty() {
            emit("assistant_text", json!({"text": mid_text}));
        }

        if tool_calls.is_empty() {
            // 终态：assistant 总结
            // ── 收尾审查层：主实现 done 后进入一次（moonviz#20 注入层配套）──
            // 确定性综合修复（逐画板 fix，幂等）→ 审查指令回注（需求完整度/连线完整度，
            // 由 LLM 在剩余预算内用工具自查补齐）→ continue 回主循环；审查后再次
            // done（文本=审查报告）走正常返回。预算不足/零产出/已审查均不触发。
            let review_start = max_steps.saturating_sub(REVIEW_STEPS);
            if !review_done && !doc_mode && state.mbt.is_some() && !state.ops.is_empty() && step < review_start {
                review_done = true;
                emit("review", json!({}));
                for ab in artboard_ids(state.mbt.as_deref().unwrap_or("")) {
                    let _ = state.moonviz_op(&format!("fix {ab}")).await;
                }
                step = review_start;
                emit(
                    "assistant_text",
                    json!({"text": "[收尾审查] 需求完整度 · 操作逻辑连线 · 综合修复——开始自查与补齐"}),
                );
                messages.push(json!({"role": "user", "content": review_prompt(instruction)}));
                continue;
            }
            let mut text = msg.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
            // 文档阶段：模型选择用纯文本回答而没调 write_doc——如实失败，不伪装成"澄清"。
            // （澄清是建画布阶段的合法意图；文档阶段要的是一份交付物，缺失就是没完成。）
            // 已写出的部分（both 模式单份先到）随 docs 交回，前端 partialDocs 保留。
            if doc_mode && !doc_satisfied(mode, &written_docs) {
                emit("assistant_text", json!({"text": text}));
                emit("failed", json!({"error": "doc_not_written", "ops": 0}));
                return json!({
                    "ok": false,
                    "error": "doc_not_written",
                    "detail": "LLM replied with text instead of calling write_doc",
                    "mode": mode,
                    "docs": Value::Object(written_docs.clone()),
                    "text": text,
                });
            }
            if state.mbt.is_none() && state.ops.is_empty() {
                // 澄清式回复（CLARIFY-FIRST）：文本即 agent 的提问——照常推送轨迹
                emit("assistant_text", json!({"text": text}));
                emit("done", json!({"stopReason": "clarify", "ops": 0}));
                return json!({
                    "ok": false, "error": "agent_no_mbt",
                    "detail": "LLM did not call any tools",
                    "ops": state.ops, "text": text,
                });
            }
            // ── 闲置画板清扫（收尾）：清本轮创建却未填充的占位画板 ──
            // 在 ensure_render 之前执行，终态渲染包含删除结果。
            let cleanup = if state.mbt.is_some() {
                sweep_idle_artboards(&mut state, &emit, &mut seq).await
            } else {
                vec![]
            };
            let cleanup_json: Vec<Value> = cleanup.iter().map(|s| json!(s)).collect();
            state.ensure_render().await;
            // 走到这里说明 assistant 已给出自然总结——即便恰在第 MAX_STEPS 轮,
            // 语义是 done;max_turns 只属于循环耗尽仍无总结的路径（循环外兜底）
            let stop = if text.trim().is_empty() && step + 1 >= max_steps { "max_turns" } else { "done" };
            if truncated && stop == "done" {
                text.push_str("\n[输出因 max_tokens 预算被截断——内容可能不完整]");
            }
            eprintln!("[agent] run end: stop={stop} ops={} text_len={}", state.ops.len(), text.len());
            emit("assistant_text", json!({"text": text}));
            let boards_n = artboard_ids(state.mbt.as_deref().unwrap_or("")).len();
            emit(
                "done",
                json!({"stopReason": stop, "ops": state.ops.len(), "boards": boards_n, "cleanup": cleanup_json}),
            );
            return json!({
                "ok": state.mbt.is_some(),
                "mbt_b64": state.mbt.as_ref().map(|m| b64_encode(m)),
                "render": state.last_render.clone(),
                "ops": state.ops,
                "revision": state.revision,
                "stopReason": stop,
                "boards": boards_n,
                "cleanup": cleanup_json,
                "text": text,
            });
        }

        // 回填 assistant 消息（含 tool_calls）后顺序执行每个调用。
        // MiniMax 多轮 tool 对话要求完整回传 assistant 消息以保留推理链。
        messages.push(Value::Object(msg));
        for call in tool_calls {
            // 取消检查点 ③：每个工具执行前——多个工具同轮时取消立即生效
            if let Some(c) = cancel {
                if c.load(std::sync::atomic::Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
            }
            let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = call.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
            let args_raw = call.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("{}");
            let trace_op = serde_json::from_str::<Value>(args_raw)
                .ok()
                .and_then(|a| a.get("op").and_then(|v| v.as_str()).map(String::from))
                .unwrap_or_else(|| args_raw.chars().take(60).collect());
            seq += 1;
            let seq_n = seq;
            emit("tool_start", json!({"seq": seq_n, "tool": name, "op": trace_op}));
            let t0 = std::time::Instant::now();
            // 畸形 JSON 带原文片段报错，模型可据此自纠（归并为 op_invalid 会多耗一轮）
            let result = match serde_json::from_str::<Value>(args_raw) {
                Err(_) => json!({"ok": false, "error": format!(
                    "op_arguments_invalid_json:{}", args_raw.chars().take(60).collect::<String>()
                )}),
                Ok(args) => match name {
                    "moonviz_op" => {
                        // 文档阶段工具面不含 moonviz_op；模型若硬调（历史残留/幻觉）也在这里挡住，
                        // 保证"文档阶段结构上不可能改画布"这一不变式不依赖提示词自觉
                        if doc_mode {
                            json!({"ok": false, "error": "doc_phase_readonly: this turn only writes documents"})
                        } else {
                            let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            state.moonviz_op(&op).await
                        }
                    }
                    "write_doc" => {
                        let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        let md = args.get("markdown").and_then(|v| v.as_str()).unwrap_or("");
                        if !matches!(kind, "prd" | "ui") {
                            json!({"ok": false, "error": "write_doc_kind_invalid: expected prd|ui"})
                        } else if md.trim().is_empty() {
                            json!({"ok": false, "error": "write_doc_empty"})
                        } else {
                            written_docs.insert(kind.to_string(), json!(md));
                            // 正文随事件下发：文档阶段没有 op/preview 可看，
                            // 前端要靠这份内容即时渲染面板——否则整个等待期是黑盒
                            emit("doc_written", json!({"kind": kind, "chars": md.chars().count(), "md": md}));
                            json!({"ok": true, "kind": kind, "chars": md.chars().count()})
                        }
                    }
                    "read_mbt" => {
                        let ab = args.get("artboard").and_then(|v| v.as_str()).unwrap_or("");
                        if ab.is_empty() {
                            state.read_mbt_outline().await
                        } else {
                            state.read_mbt_artboard(ab).await
                        }
                    }
                    "list_components" => state.list_components().await,
                    other => json!({"ok": false, "error": format!("unknown_tool:{other}")}),
                },
            };
            let ms = t0.elapsed().as_millis() as u64;
            let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let err = result.get("error").and_then(|v| v.as_str()).map(String::from);
            eprintln!(
                "[agent] #{seq} {} `{}` -> {}{}{}",
                name,
                trace_op.chars().take(70).collect::<String>(),
                if ok { "ok" } else { "FAIL" },
                if ok { format!(" {ms}ms") } else { format!(" {}ms", ms) },
                match &err { Some(e) => format!(" error={e}"), None => String::new() },
            );
            let mut ev = json!({"seq": seq_n, "ok": ok, "ms": ms});
            if let Some(e) = &err {
                ev["error"] = json!(e);
            }
            // 0.2 规范符合性：generate 信封的 spec_violations[] 随轨迹下发
            // （前端终态卡/轨迹行可直接呈现「规范偏差 N 条」；模型消息里本来就有）
            if name == "moonviz_op" {
                if let Some(sv) = result.get("spec_violations").and_then(|v| v.as_array()) {
                    if !sv.is_empty() {
                        ev["spec_violations"] = json!(sv.len());
                    }
                }
            }
            emit("tool_end", ev);
            // 同步渲染预览：moonviz_op 成功提交后节流推送最新 canonical（≥1.5s 一次），
            // 前端 wasm 渲染为画布预览——不落事实源（终态回灌收口）；实现层能力，引擎无感
            if name == "moonviz_op" && ok && last_preview.elapsed() >= std::time::Duration::from_millis(1500) {
                last_preview = std::time::Instant::now();
                if let Some(m) = state.mbt.clone() {
                    preview_seq += 1;
                    emit("preview", json!({"mbt_b64": b64_encode(&m), "preview_seq": preview_seq}));
                }
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": serde_json::to_string(&result).unwrap_or_else(|_| "{}".into()),
            }));
            // 实时状态卡（追加式上下文的「尾」）：mutating op 的信封带宿主富集的
            // artboards 索引——就地换算成 rev/各板节点数的一行 state 附加进 tool
            // 内容。模型在最新 token 位置永远看得到全局真相，无须 read_mbt 对账；
            // 结构类 op 后顺带刷新 flow 计数（其余 op 沿用缓存值）。历史消息
            // 不改写——旧 state 自然变陈旧史，前缀缓存全程命中。
            if name == "moonviz_op" {
                if let Some(arts) = result.get("artboards") {
                    let head = trace_op.split_whitespace().next().unwrap_or("");
                    const FLOW_OPS: [&str; 8] = ["flow", "unflow", "interact", "uninteract", "generate", "create", "duplicate", "delete-artboard"];
                    let mut wire = result.clone();
                    if FLOW_OPS.contains(&head) {
                        let fl = state.host.call("session_flows", state.mbt.as_deref().unwrap_or(""), "").await.unwrap_or(json!({}));
                        state.flows = fl.get("data").and_then(|v| v.as_array()).map(|a| a.len());
                    }
                    wire["state"] = json!(compose_state_line(arts, state.revision, state.flows));
                    if let Some(last) = messages.last_mut() {
                        last["content"] = json!(serde_json::to_string(&wire).unwrap_or_else(|_| "{}".into()));
                    }
                }
            }
        }
        // ── 文档阶段收尾：write_doc 成功即任务完成，不再进主循环 ──
        // 不等模型自己给总结（它没有再调工具的理由，多等一轮纯浪费 token）：
        // 拿到期望的那份文档就返回；both（组合请求）则两份齐再退。
        if doc_mode && doc_satisfied(mode, &written_docs) {
            // msg 已在工具循环前 move 进 messages；这里用当时取出的 mid_text
            let text = mid_text.to_string();
            if !text.trim().is_empty() {
                emit("assistant_text", json!({"text": text}));
            }
            let docs = Value::Object(written_docs.clone());
            let kind = mode.unwrap_or("").to_string();
            eprintln!("[agent] doc end: kind={kind} docs={}", written_docs.len());
            emit(
                "done",
                json!({"stopReason": "done", "ops": 0, "docs": written_docs.len(), "kind": kind}),
            );
            return json!({
                "ok": true,
                "stopReason": "done",
                "mode": mode,
                "docs": docs,
                "ops": [],
                "text": text,
            });
        }
    }

    // 用户取消：终态事件已在 finish_cancelled 内发出，这里直接返回部分结果。
    // 必须先于 max_turns / doc_not_written 兜底——取消不是这两种异常。
    if cancelled {
        return finish_cancelled(&mut state, &emit).await;
    }

    // 跑满步数：尽力返回当前状态。
    // 必须如实报 doc_not_written 并把**已经写出来的**文档交回（否则前端只能显示
    // fxsdk_failed，用户拿不到任何已产出的内容）。
    if doc_mode {
        let want = match mode {
            Some("prd") => "prd",
            Some("ui") => "ui",
            Some("both") => "both",
            _ => "",
        };
        emit(
            "failed",
            json!({"error": "doc_not_written", "ops": 0, "kind": want, "docs": written_docs.len()}),
        );
        eprintln!("[agent] doc end: stop=max_turns kind={want} docs={}", written_docs.len());
        return json!({
            "ok": false,
            "error": "doc_not_written",
            "detail": format!("model exhausted {max_steps} steps without delivering kind={want}"),
            "mode": mode,
            "docs": Value::Object(written_docs),
            "ops": [],
            "stopReason": "max_turns",
            "text": "",
        });
    }

    // 收尾审查已入场但预算耗尽：主体构建在进入审查前就由模型自行宣告完成
    // （review 只在「无工具调用的终态文本」后注入），此时按 done 收尾——
    // 报 max_turns 会让前端弹红色「步数耗尽」，与实际交付状态不符。
    // 真·预算耗尽（未进审查）仍走下面的 max_turns 分支。
    if review_done {
        let cleanup = if state.mbt.is_some() {
            sweep_idle_artboards(&mut state, &emit, &mut seq).await
        } else {
            vec![]
        };
        let cleanup_json: Vec<Value> = cleanup.iter().map(|s| json!(s)).collect();
        state.ensure_render().await;
        let boards_n = artboard_ids(state.mbt.as_deref().unwrap_or("")).len();
        let text = "[收尾审查] 审查阶段步数用尽——主体构建已完成，已保留全部成果。";
        emit("assistant_text", json!({"text": text}));
        emit(
            "done",
            json!({"stopReason": "done", "ops": state.ops.len(), "boards": boards_n, "cleanup": cleanup_json}),
        );
        eprintln!(
            "[agent] run end: stop=done (review budget exhausted) ops={}",
            state.ops.len()
        );
        return json!({
            "ok": state.mbt.is_some(),
            "mbt_b64": state.mbt.as_ref().map(|m| b64_encode(m)),
            "render": state.last_render.clone(),
            "ops": state.ops,
            "revision": state.revision,
            "stopReason": "done",
            "boards": boards_n,
            "cleanup": cleanup_json,
            "text": text,
        });
    }

    // 轨迹终态事件必须显式发出——此前该路径零事件，前端时间线既不知道运行已结束、
    // 更无法分辨正常/异常（stopReason 只存在于返回契约，实时轨迹看不到）
    state.ensure_render().await;
    let boards_n = artboard_ids(state.mbt.as_deref().unwrap_or("")).len();
    // cleanup 恒空：本路径不跑收尾清扫（尽力返回，不做变更类操作）——boards 口径
    // 含本轮产生却未填的闲置板，与 done 路径（清扫后计数）刻意不同源
    emit("done", json!({"stopReason": "max_turns", "ops": state.ops.len(), "boards": boards_n, "cleanup": []}));
    eprintln!("[agent] run end: stop=max_turns ops={}", state.ops.len());
    json!({
        "ok": state.mbt.is_some(),
        "mbt_b64": state.mbt.as_ref().map(|m| b64_encode(m)),
        "render": state.last_render.clone(),
        "ops": state.ops,
        "stopReason": "max_turns",
        "boards": boards_n,
        "text": "",
    })
}

/// 中途失败的部分状态返回：零操作 → 纯失败；有已提交工作 → ok:true +
/// partial_error 说明，前端照常应用 mbt_b64/render 并提示部分完成。
/// 取消收尾（用户主动中断）：与中途失败同构——已完成部分保留（ok 反映
/// mbt 有无，partial_error=cancelled 供前端辨识）；stopReason=cancelled
/// 让前端区分「用户取消」与异常终止。终态事件照发（轨迹二元卡契约）。
async fn finish_cancelled(
    state: &mut EngineState<'_>,
    emit: &(dyn Fn(&str, Value) + Send + Sync + '_),
) -> Value {
    emit(
        "done",
        json!({"stopReason": "cancelled", "ops": state.ops.len()}),
    );
    let mut v = finish_partial(state, "cancelled").await;
    if let Some(o) = v.as_object_mut() {
        o.insert("stopReason".into(), json!("cancelled"));
        if state.mbt.is_some() {
            // 取消不是失败：已提交的工作有效（与中途失败的 ok 语义一致）
            o.insert("ok".into(), json!(true));
        }
    }
    v
}

async fn finish_partial(state: &mut EngineState<'_>, error: &str) -> Value {
    if state.mbt.is_none() && state.ops.is_empty() {
        return json!({"ok": false, "error": error, "ops": [], "text": ""});
    }
    state.ensure_render().await;
    json!({
        "ok": state.mbt.is_some(),
        "partial_error": error,
        "mbt_b64": state.mbt.as_ref().map(|m| b64_encode(m)),
        "render": state.last_render.clone(),
        "ops": state.ops,
        "revision": state.revision,
        "stopReason": "error",
        "text": "",
    })
}

/// 终态 rebase（docs/agent-rebase.md 方案 C）：agent run 是秒级长任务，期间人类
/// 画布 op 可能已推进前端 canonical——整体回灌 run 终态文档会覆盖丢失人类编辑。
/// 把 run 的变更 op 流按执行序重放到**最新 canonical** 上：会话复用使命重放
/// 0.37ms/op；AgentGate 逐条重校验，「拒绝即跳过并报告」（op 在新基底上合法失效
/// 不是错误，宁缺勿债绝不留 gate debt）；只读 op 过滤（无副作用）。
/// 失败信封保留引擎错误原文（skipped[].error），供前端轨迹呈现与模型可见性。
/// rebase 的动词路由：与 `EngineState::moonviz_op` 的 session 特判保持同构。
/// `generate` / `constrain` 只存在于 session 管道——`session_apply_agent` 会以
/// `mbt_operation_unsupported` 拒绝它们。若不在此分流，用户在 agent 跑动期间做了
/// 任何人类编辑，rebase 就会把本次 run 里**所有** generate 记为 skipped，
/// 而 generate 正是建页主路径 → 原型几乎空白（静默的数据丢失）。
fn rebase_via(r: &Value) -> bool {
    r.get("ok") == Some(&json!(true)) && r.get("mbt").and_then(|v| v.as_str()).is_some()
}

async fn rebase_apply_one(host: &EngineHost, cur: &str, op: &str) -> Result<Value, String> {
    let head = op.split_whitespace().next().unwrap_or("");
    let (fn_name, args): (&str, String) = match head {
        // #24：generate 的记录形如 `<intent> [as <name>] spec=<json>`——必须与
        // 实时路由同解析（三段式），直接把尾巴丢给宿主会让 spec= 混进 intent。
        "generate" => {
            let (intent, name, spec) = parse_generate_args(&op["generate".len()..]);
            ("session_generate", generate_call_op(&intent, &name, &spec))
        }
        "constrain" => (
            "session_constrain",
            op["constrain".len()..].trim().to_string(),
        ),
        _ => ("session_apply_agent", op.to_string()),
    };
    host.call(fn_name, cur, &args).await
}

pub async fn rebase_ops(host: &EngineHost, latest_mbt: &str, ops: &[String]) -> Value {
    let mut cur = latest_mbt.to_string();
    let mut applied: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for op in ops.iter().filter(|o| !is_readonly_op(o)) {
        // host 级失败（trap/腐坏读等 Err）与门拒绝同语义：跳过并保留错误原文，
        // 不中断整个 rebase（宿主随后自会弃缓存，下次按权威 canonical 重开）
        let r = match rebase_apply_one(host, &cur, op).await {
            Ok(r) => r,
            Err(e) => {
                skipped.push(json!({"op": op, "error": e}));
                continue;
            }
        };
        if rebase_via(&r) {
            cur = r.get("mbt").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            applied.push(json!(op));
        } else {
            skipped.push(json!({
                "op": op,
                "error": r.get("error").cloned().unwrap_or(json!("rebase_op_failed")),
            }));
        }
    }
    json!({
        "ok": true,
        "mbt_b64": b64_encode(&cur),
        "applied": applied,
        "skipped": skipped,
    })
}

/// /models 端点：OpenAI 兼容模型列表（设置面板「获取模型」）。
/// 与 run 路径不同：base_url 必填（空值报错，绝不静默替换默认端点——
/// 用户的 api_key 不能被发往未配置的目的地）。
pub async fn list_models(base_url: &str, api_key: &str) -> Value {
    if api_key.trim().is_empty() {
        return json!({"ok": false, "error": "api_key_missing"});
    }
    if base_url.trim().is_empty() {
        return json!({"ok": false, "error": "models_base_url_required"});
    }
    let Some(base) = safe_base_url(base_url) else {
        return json!({"ok": false, "error": "base_url_must_be_https"});
    };
    // 协议分叉（与 chat_once 一致）：Anthropic 端点列模型在 /v1/models 且用
    // x-api-key；OpenAI 兼容端点保持 {base}/models + bearer。
    // 前端另有快照兜底，但端点可用时不该用错协议去问。
    let protocol = protocol_for(&base);
    let base_no_v1 = base
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .unwrap_or_else(|| base.trim_end_matches('/'));
    let url = match protocol {
        Protocol::OpenAi => format!("{}/models", base.trim_end_matches('/')),
        Protocol::Anthropic => format!("{base_no_v1}/v1/models"),
    };
    // 同 chat client：loopback 绕过代理（macOS 系统代理会拦本机请求，2026-10-31 实测）
    let lhost = reqwest::Url::parse(&base)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_default();
    let mut client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none()); // 同 chat client：不跟重定向
    if lhost == "127.0.0.1" || lhost == "localhost" || lhost == "[::1]" {
        client = client.no_proxy();
    }
    let client = client.build();
    let Ok(client) = client else {
        return json!({"ok": false, "error": "client_build_failed"});
    };
    let request = match protocol {
        Protocol::OpenAi => client.get(&url).bearer_auth(api_key),
        Protocol::Anthropic => client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
    };
    let resp = match request.send().await {
        Ok(r) => r,
        Err(e) => return json!({"ok": false, "error": format!("models_fetch_failed:{e}")}),
    };
    let status = resp.status();
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return json!({"ok": false, "error": format!("models_http_{}", status.as_u16())}),
    };
    if !status.is_success() {
        return json!({"ok": false, "error": format!("models_http_{}", status.as_u16())});
    }
    let arr = body
        .get("data")
        .and_then(|v| v.as_array().cloned())
        .or_else(|| body.get("models").and_then(|v| v.as_array().cloned()))
        .unwrap_or_default();
    let models: Vec<Value> = arr
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?;
            // 能力字段按需透传（审查 D6）：OpenAI 风格 /models 通常只有 id，但部分
            // 端点（OpenRouter 类）带上下文长度/定价/参数支持——有就带回，没有不造；
            // 档位收紧的权威仍是 models.dev 快照（前端 fillModelHints）
            let mut o = serde_json::Map::new();
            o.insert("id".into(), json!(id));
            for k in ["name", "context_length", "pricing", "supported_parameters", "owned_by"] {
                if let Some(v) = m.get(k) {
                    o.insert(k.into(), v.clone());
                }
            }
            Some(Value::Object(o))
        })
        .collect();
    json!({"ok": true, "models": models})
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 引擎 #24 的 design spec 样例（紧凑 JSON，与 DESIGN.md 载荷同 schema）。
    /// 测试里的 generate 必须带 spec——引擎已把「无 spec」变成显式失败
    /// （design_spec_required + 草案），不再静默用内置规范。
    const TEST_SPEC: &str = r##"{"v":1,"palette":{"primary":"#123456","background":"#FFFFFF","surface":"#F6F7F9","text":"#1A1C1E","muted":"#6B7280","danger":"#DC2626","success":"#16A34A"},"typography":{"h1":32,"h2":24,"body":14},"radius":{"sm":8,"md":12,"lg":16}}"##;

    /// generate 参数解析（#24）：spec= 是可含空白的 JSON，`as <name>` 仍生效。
    #[test]
    fn generate_args_parse_spec_and_name() {
        let (i, n, s) = parse_generate_args("登录页 as home");
        assert_eq!((i.as_str(), n.as_str(), s.as_str()), ("登录页", "home", ""));
        let (i, n, s) = parse_generate_args(r#"登录页 as home spec={"v":1}"#);
        assert_eq!((i.as_str(), n.as_str(), s.as_str()), ("登录页", "home", r#"{"v":1}"#));
        // spec 内的空白不得被当作 as/name 的分界
        let (i, n, s) = parse_generate_args(r#"首页 列表 as home spec={"v": 1, "palette": {}}"#);
        assert_eq!(i, "首页 列表");
        assert_eq!(n, "home");
        assert_eq!(s, r#"{"v": 1, "palette": {}}"#);
        // 无名 spec
        let (i, n, s) = parse_generate_args(r#"设置页 spec={"v":1}"#);
        assert_eq!((i.as_str(), n.as_str()), ("设置页", ""));
        assert_eq!(s, r#"{"v":1}"#);
    }

    /// 三段式 op 契约：intent␟name␟spec（宿主按此装载 in/arg/arg2 三槽）。
    #[test]
    fn generate_call_op_is_three_part() {
        let op = generate_call_op("登录页", "home", r#"{"v":1}"#);
        let mut parts = op.split('\u{1f}');
        assert_eq!(parts.next(), Some("登录页"));
        assert_eq!(parts.next(), Some("home"));
        assert_eq!(parts.next(), Some(r#"{"v":1}"#));
    }

    /// wire 契约：类型层 tools 序列化必须保留 "type":"function" 判别字段
    /// （裸 ChatCompletionTool 不带 tag；SDK 升级若改变 wire 形状，此处必红）。
    #[test]
    fn tools_schema_wire_shape_anchor() {
        let arr = tools_schema().as_array().expect("tools 必须是数组").clone();
        assert_eq!(arr.len(), 3, "工具数量变了：{arr:?}");
        let names: Vec<&str> = arr
            .iter()
            .map(|t| t["function"]["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["moonviz_op", "read_mbt", "list_components"]);
        for t in &arr {
            assert_eq!(t["type"], "function", "wire 判别字段缺失：{t}");
            assert!(t["function"]["description"].is_string());
            assert!(t["function"]["parameters"].is_object());
        }
        assert_eq!(arr[0]["function"]["parameters"]["required"], json!(["op"]));
    }

    /// wire 契约：typed 骨架不得吞掉 messages 的非标字段——MiniMax 多轮要求
    /// assistant 消息（含 reasoning_content）逐字回传，typed 往返会静默丢字段。
    #[test]
    fn openai_request_body_preserves_raw_messages() {
        let messages = vec![
            json!({"role": "assistant", "content": "plan", "reasoning_content": "chain-of-thought",
                   "tool_calls": [{"id": "c1", "type": "function",
                                   "function": {"name": "moonviz_op", "arguments": "{\"op\":\"list\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "{\"ok\":true}"}),
        ];
        let body = openai_request_body("MiniMax-M2", "high", &messages);
        assert_eq!(body["model"], "MiniMax-M2");
        let msgs = body["messages"].as_array().expect("messages 数组").clone();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["reasoning_content"], "chain-of-thought");
        assert_eq!(msgs[1]["tool_call_id"], "c1");
        assert_eq!(body["tools"].as_array().expect("tools").len(), 3);
        // 未设置的 optional 字段不得出现在 wire 上（SDK skip_serializing_if 契约）
        assert!(body.get("stream").is_none());
    }

    /// L2：逐模型上下文窗口（models.json limit.context）；未命中/空名回落保守默认，
    /// 带前缀形态（"provider/model"）取末段命中，16K 下限防上游脏数据。
    #[test]
    fn model_context_window_lookup_and_default() {
        assert_eq!(model_context_window("zz-definitely-unknown-9"), DEFAULT_CONTEXT_TOKENS);
        assert_eq!(model_context_window(""), DEFAULT_CONTEXT_TOKENS);
        assert_eq!(model_context_window("   "), DEFAULT_CONTEXT_TOKENS);
        let doc = crate::models::snapshot_document();
        let any = doc
            .get("providers")
            .and_then(|v| v.as_object())
            .and_then(|ps| ps.values().next())
            .and_then(|p| p.get("models"))
            .and_then(|m| m.as_object())
            .and_then(|ms| ms.keys().next().cloned())
            .expect("models.json 快照非空");
        assert!(
            model_context_window(&any) >= 16 * 1024,
            "快照内模型 {any} 应查到窗口（含下限保护）"
        );
        assert!(
            model_context_window(&format!("zz-prefix/{any}")) >= 16 * 1024,
            "带 provider 前缀的模型名应取末段命中"
        );
    }

    /// L0：剥 check 围栏块保 id（fixture 结构照真机 canonical：每画板一对
    /// ```mbt 视觉声明 + ```mbt check 逐字重复声明 + assert）。
    #[test]
    fn strip_mbt_check_blocks_preserves_ids() {
        let fixture = "---\nmoonviz:\n  format: visual-document\n  revision: 11\n---\n\n# doc\n\n\
<!-- moonviz:artboard login -->\n```mbt\nfn visual_login() -> @decl.Prototype {\n  \
let page = @decl.prototype(name=\"login\", width=390.0, height=844.0)\n  \
page.add(@decl.generic_node(id=\"welcome_title\",component=\"heading\"))\n  \
page.add(@decl.generic_node(id=\"email_input\",component=\"text_input\"))\n  page\n}\n```\n\n\
```mbt check\ntest \"login visual declaration\" {\n  \
let page = @decl.prototype(name=\"login\", width=390, height=844)\n  \
page.add(@decl.generic_node(id=\"welcome_title\",component=\"heading\"))\n  \
page.add(@decl.generic_node(id=\"email_input\",component=\"text_input\"))\n  \
assert_eq(page.check().length(), 0)\n}\n```\n";
        let stripped = strip_mbt_check_blocks(fixture);
        assert!(!stripped.contains("```mbt check"), "check 围栏必须全部剥除");
        assert!(stripped.contains("id=\"welcome_title\""), "节点 id 不得丢失");
        assert!(stripped.contains("id=\"email_input\""), "节点 id 不得丢失");
        assert!(stripped.contains("fn visual_login"), "视觉声明块必须保留");
        assert!(stripped.len() < fixture.len() * 3 / 4, "体积应显著缩小");
        // 畸形输入（无闭合 fence）：保守保留
        let malformed = "```mbt check\nnever closed";
        assert!(strip_mbt_check_blocks(malformed).contains("never closed"));
        // 不含 check 块的输入原样返回
        assert_eq!(strip_mbt_check_blocks("plain"), "plain");
    }

    /// L0：export-* 信封化 + 检视类超限截断；失败信封不截。
    #[test]
    fn shape_readonly_result_envelope_and_cap() {
        let env = shape_readonly_result(
            "export-svg wl",
            json!({"ok": true, "svg": "<svg>".repeat(5000)}),
        );
        assert_eq!(env["ok"], json!(true));
        assert!(env["bytes"].as_u64().unwrap() > 20_000);
        assert!(env["head"].as_str().unwrap().chars().count() <= 400);
        assert!(env.get("svg").is_none(), "渲染体不得整段入历史");
        let small = shape_readonly_result("lint wl", json!({"ok": true, "lint": ["x"]}));
        assert_eq!(small["result"]["lint"], json!(["x"]), "小结果原样放行");
        let big = shape_readonly_result(
            "critique wl",
            json!({"ok": true, "issues": "x".repeat(20_000)}),
        );
        assert_eq!(big["truncated"], json!(true));
        assert!(big["result"].as_str().unwrap().contains("[truncated"));
        let fail = shape_readonly_result("lint wl", json!({"ok": false, "error": "unknown_artboard:wl"}));
        assert_eq!(fail["error"], json!("unknown_artboard:wl"), "失败信封必须完整回传");
    }

    /// L1：同类工具只留最新，旧结果占位；消息数与 tool_call_id 配对不变。
    #[test]
    fn supersede_keeps_latest_and_pairing() {
        let tool_msg = |id: &str, content: Value| {
            json!({"role": "tool", "tool_call_id": id, "content": serde_json::to_string(&content).unwrap()})
        };
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read_mbt", "arguments": "{}"}},
                {"id": "c2", "type": "function", "function": {"name": "list_components", "arguments": "{}"}}]}),
            tool_msg("c1", json!({"ok": true, "mbt": "OLD"})),
            tool_msg("c2", json!({"ok": true, "components": [{"id": "badge"}]})),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c3", "type": "function", "function": {"name": "read_mbt", "arguments": "{}"}}]}),
            tool_msg("c3", json!({"ok": true, "mbt": "NEW"})),
        ];
        let shaped = supersede_stale_tool_results(&messages);
        assert_eq!(shaped.len(), messages.len(), "绝不删消息（tool_call_id 配对硬约束）");
        assert_eq!(shaped[5]["content"], messages[5]["content"], "最新 read_mbt 原样保留");
        let old = shaped[3]["content"].as_str().unwrap();
        assert!(old.contains("superseded") && old.contains("read_mbt"), "旧 read_mbt 应被占位：{old}");
        assert_eq!(shaped[4]["content"], messages[4]["content"], "唯一的 list_components 保留");
        assert_eq!(shaped[3]["tool_call_id"], json!("c1"), "tool_call_id 不变");
    }

    /// L2：预算超限的激进裁剪只动最近 N 条之外的 tool 内容。
    #[test]
    fn elide_keeps_recent_tool_contents() {
        let messages: Vec<Value> = (0..8)
            .map(|i| {
                json!({"role": "tool", "tool_call_id": format!("c{i}"),
                       "content": format!("{{\\\"payload\\\":\\\"{}\\\"}}", "x".repeat(100))})
            })
            .chain(std::iter::once(json!({"role": "assistant", "content": "done"})))
            .collect();
        let (shaped, elided) = elide_stale_tool_contents(&messages);
        assert_eq!(shaped.len(), messages.len());
        let one = messages[0]["content"].as_str().unwrap().len();
        assert_eq!(elided, 2 * one, "只有最早的 2 条被占位（keep={}）", RECENT_TOOL_KEEP);
        assert!(shaped[0]["content"].as_str().unwrap().contains("elided"));
        assert!(shaped[7]["content"].as_str().unwrap().contains("payload"), "最近结果保留");
        assert_eq!(shaped[8]["content"], json!("done"), "非 tool 消息不动");
    }

    #[test]
    fn thinking_family_table() {
        // auto：任何模型都不注入
        assert_eq!(thinking_extra_body("GLM-5.3", "auto", Protocol::OpenAi), None);
        // GLM-5.3 / 5.3-flash（bigmodel 与 z.ai 同构）：强制思考，off/low→low、medium/high→high、max→max
        assert_eq!(thinking_extra_body("glm-5.3", "off", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("GLM-5.3-Flash", "low", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("glm-5.3", "medium", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        assert_eq!(thinking_extra_body("glm-5.3", "max", Protocol::OpenAi), Some(json!({"reasoning_effort": "max"})));
        // GLM-5.2：开关 + 全档
        assert_eq!(thinking_extra_body("glm-5.2", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        assert_eq!(thinking_extra_body("glm-5.2", "max", Protocol::OpenAi), Some(json!({"reasoning_effort": "max"})));
        assert_eq!(thinking_extra_body("glm-5.2", "medium", Protocol::OpenAi), Some(json!({"reasoning_effort": "medium"})));
        // Kimi k3 / kimi-for-coding（订阅）：恒开，off→none，medium→high
        assert_eq!(thinking_extra_body("kimi-k3", "off", Protocol::OpenAi), Some(json!({"reasoning_effort": "none"})));
        assert_eq!(thinking_extra_body("kimi-k3", "medium", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        assert_eq!(thinking_extra_body("kimi-k3", "max", Protocol::OpenAi), Some(json!({"reasoning_effort": "max"})));
        assert_eq!(thinking_extra_body("kimi-for-coding", "low", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("k3-256k", "high", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        // Kimi k2.x：仅开关，等级不传
        assert_eq!(thinking_extra_body("kimi-k2.6", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        assert_eq!(thinking_extra_body("kimi-k2.6", "high", Protocol::OpenAi), None);
        assert_eq!(thinking_extra_body("kimi-k2.7-code", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        // DeepSeek：开关 + effort（medium 服务端映射）
        assert_eq!(thinking_extra_body("deepseek-flash", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        assert_eq!(thinking_extra_body("deepseek-flash", "medium", Protocol::OpenAi), Some(json!({"reasoning_effort": "medium"})));
        assert_eq!(thinking_extra_body("deepseek-v4-pro", "high", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        // MiniMax：仅开关
        assert_eq!(thinking_extra_body("MiniMax-M3", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        assert_eq!(thinking_extra_body("MiniMax-M3", "high", Protocol::OpenAi), None);
        assert_eq!(thinking_extra_body("MiniMax-M2.7", "max", Protocol::OpenAi), None);
        // StepFun（含 Step Plan）：三档 effort，off→low，max→high
        assert_eq!(thinking_extra_body("step-3.7-flash", "low", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("step-3.7-flash", "off", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("step-3.7-flash", "medium", Protocol::OpenAi), Some(json!({"reasoning_effort": "medium"})));
        assert_eq!(thinking_extra_body("step-3.5-flash", "max", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        // Qwen：仅 vLLM 方言 off
        assert_eq!(thinking_extra_body("qwen3-max", "off", Protocol::OpenAi), Some(json!({"chat_template_kwargs": {"enable_thinking": false}})));
        assert_eq!(thinking_extra_body("qwen3-max", "high", Protocol::OpenAi), None);
        // 旧值 on → high
        assert_eq!(thinking_extra_body("deepseek-flash", "on", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
        assert_eq!(thinking_extra_body("MiniMax-M3", "on", Protocol::OpenAi), None); // 开关型家族 on→high 仍不传等级
        // GLM-5.2 low 档 + 未知模型 off(直传标准字段)——方言表覆盖差补锁
        assert_eq!(thinking_extra_body("glm-5.2", "low", Protocol::OpenAi), Some(json!({"reasoning_effort": "low"})));
        assert_eq!(thinking_extra_body("mystery-model", "off", Protocol::OpenAi), Some(json!({"thinking": {"type": "disabled"}})));
        // 未知模型：OpenAI 标准字段直传
        assert_eq!(thinking_extra_body("some-model", "high", Protocol::OpenAi), Some(json!({"reasoning_effort": "high"})));
    }

    /// list_models 也必须协议分叉：Anthropic 端点列模型在 /v1/models + x-api-key，
    /// OpenAI 端点保持 {base}/models + bearer（此前只分裂了 chat_once）。
    #[tokio::test]
    async fn list_models_uses_correct_protocol() {
        let (port, mock, bodies) = spawn_mock_llm(vec![
            json!({"data": [{"id": "MiniMax-M3"}, {"id": "MiniMax-M2.1"}]}),
        ])
        .await;
        // Anthropic 端点（快照记录值形态：尾部带 /v1）
        let out = list_models(&format!("http://127.0.0.1:{port}/anthropic/v1"), "sk-test").await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        let ids = out["models"]
            .as_array()
            .map(|a| a.iter().filter_map(|m| m.get("id").and_then(|v| v.as_str())).collect::<Vec<_>>())
            .unwrap_or_default();
        assert_eq!(ids, vec!["MiniMax-M3", "MiniMax-M2.1"]);
        let bs = bodies.lock().unwrap();
        assert!(
            bs[0].starts_with("GET /anthropic/v1/models "),
            "Anthropic 端点应请求 /anthropic/v1/models，实际：{}",
            bs[0].lines().next().unwrap_or("")
        );

        // OpenAI 端点回归：/models 路径不变
        let (port2, mock2, bodies2) = spawn_mock_llm(vec![
            json!({"data": [{"id": "deepseek-flash"}]}),
        ])
        .await;
        let out2 = list_models(&format!("http://127.0.0.1:{port2}/v1"), "sk-test").await;
        mock2.abort();
        assert_eq!(out2["ok"], json!(true), "{out2}");
        let bs2 = bodies2.lock().unwrap();
        assert!(
            bs2[0].starts_with("GET /v1/models "),
            "OpenAI 端点应请求 /v1/models，实际：{}",
            bs2[0].lines().next().unwrap_or("")
        );
    }

    #[test]
    fn protocol_detection() {
        assert_eq!(protocol_for("https://api.deepseek.com"), Protocol::OpenAi);
        assert_eq!(protocol_for("https://api.minimax.cn/v1"), Protocol::OpenAi);
        assert_eq!(protocol_for("https://open.bigmodel.cn/api/paas/v4"), Protocol::OpenAi);
        // MiniMax 官方推荐的 Anthropic 兼容端点（含路径段）
        assert_eq!(protocol_for("https://api.minimax.io/anthropic"), Protocol::Anthropic);
        assert_eq!(protocol_for("https://api.minimaxi.com/anthropic"), Protocol::Anthropic);
        // 官方 Anthropic
        assert_eq!(protocol_for("https://api.anthropic.com"), Protocol::Anthropic);
        // 大小写不敏感
        assert_eq!(protocol_for("https://api.minimax.io/ANTHROPIC"), Protocol::Anthropic);
        // 快照记录值形态（尾部带 /v1）也识别
        assert_eq!(protocol_for("https://api.minimax.io/anthropic/v1"), Protocol::Anthropic);
        // 负例：/anthropic 只在路径尾部才算——代理网关名不得误判
        assert_eq!(protocol_for("https://proxy.com/anthropic-proxy/v1"), Protocol::OpenAi);
        assert_eq!(protocol_for("https://gw.corp/api/anthropic-gateway/v1"), Protocol::OpenAi);
        // 负例：host 前缀伪装不得命中
        assert_eq!(protocol_for("https://anthropic.example.com/v1"), Protocol::OpenAi);
        assert_eq!(protocol_for("https://api.anthropic.com.evil.net/v1"), Protocol::OpenAi);
    }

    #[test]
    fn anthropic_thinking_dialect() {
        // MiniMax 家族在 anthropic 端点上：thinking{enabled,budget_tokens}
        assert_eq!(
            thinking_extra_body("MiniMax-M3", "high", Protocol::Anthropic),
            Some(json!({"thinking": {"type": "enabled", "budget_tokens": 16384}}))
        );
        assert_eq!(
            thinking_extra_body("MiniMax-M3", "low", Protocol::Anthropic),
            Some(json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}))
        );
        assert_eq!(thinking_extra_body("MiniMax-M3", "max", Protocol::Anthropic),
            Some(json!({"thinking": {"type": "enabled", "budget_tokens": 32768}})));
        assert_eq!(
            thinking_extra_body("MiniMax-M3", "medium", Protocol::Anthropic),
            Some(json!({"thinking": {"type": "enabled", "budget_tokens": 8192}}))
        );
        // off/auto → 不注入（Anthropic 省略即关闭）
        assert_eq!(thinking_extra_body("MiniMax-M3", "off", Protocol::Anthropic), None);
        assert_eq!(thinking_extra_body("MiniMax-M3", "auto", Protocol::Anthropic), None);
        // 非 MiniMax 模型在 anthropic 上不注入（官方 Claude 无档位知识）
        assert_eq!(thinking_extra_body("claude-4", "high", Protocol::Anthropic), None);
        // OpenAI 协议行为不变（回归锁）
        assert_eq!(
            thinking_extra_body("MiniMax-M3", "off", Protocol::OpenAi),
            Some(json!({"thinking": {"type": "disabled"}}))
        );
    }

    #[test]
    fn anthropic_message_conversion() {
        let msgs = vec![
            json!({"role": "system", "content": "sys prompt"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "let me", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read_mbt", "arguments": "{}"}},
                {"id": "c2", "type": "function", "function": {"name": "moonviz_op", "arguments": "{\"op\": \"lint lg\"}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "{\"ok\":true}"}),
            json!({"role": "tool", "tool_call_id": "c2", "content": "{\"ok\":true}"}),
        ];
        let (system, out) = to_anthropic_messages(&msgs);
        assert_eq!(system.as_deref(), Some("sys prompt"));
        // user + assistant + 1 条合并后的 tool_result user 消息 = 3 条
        assert_eq!(out.len(), 3, "连续 tool 消息必须合并为单条 user 消息");
        // assistant 消息：text 块 + 2 个 tool_use 块
        let a = &out[1];
        assert_eq!(a["role"], "assistant");
        let blocks = a["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "c1");
        assert_eq!(blocks[1]["name"], "read_mbt");
        assert_eq!(blocks[2]["input"]["op"], "lint lg");
        // tool 结果合并为单条 user 消息，含两个 tool_result 块
        let u = &out[2];
        assert_eq!(u["role"], "user");
        let trs = u["content"].as_array().unwrap();
        assert_eq!(trs.len(), 2);
        assert_eq!(trs[0]["type"], "tool_result");
        assert_eq!(trs[0]["tool_use_id"], "c1");
    }

    #[test]
    fn anthropic_response_normalization() {
        let anthropic = json!({
            "content": [
                {"type": "text", "text": "I will check"},
                {"type": "tool_use", "id": "tu1", "name": "moonviz_op", "input": {"op": "lint lg"}}
            ],
            "stop_reason": "tool_use"
        });
        let norm = normalize_anthropic_response(&anthropic);
        let msg = norm.pointer("/choices/0/message").unwrap();
        assert_eq!(msg["content"], "I will check");
        let tcs = msg["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0]["id"], "tu1");
        assert_eq!(tcs[0]["function"]["name"], "moonviz_op");
        // arguments 必须是 JSON 字符串（OpenAI 形状，主循环按此解析）
        assert_eq!(tcs[0]["function"]["arguments"], "{\"op\":\"lint lg\"}");
    }

    #[test]
    fn readonly_routing() {
        // 无参清点类
        assert!(is_readonly_op("list"));
        assert!(is_readonly_op("flows"));
        assert!(is_readonly_op("list-components"));
        assert!(is_readonly_op("list-themes"));
        assert!(is_readonly_op("list-ops"));
        assert!(is_readonly_op("benchmark"));
        // 带画板参数的检视类（引擎 0.1.0 新增：spec/missing/doc-json/states/interactions/export-svg）
        assert!(is_readonly_op("spec login"));
        assert!(is_readonly_op("missing login"));
        assert!(is_readonly_op("doc-json login"));
        assert!(is_readonly_op("states login"));
        assert!(is_readonly_op("interactions login"));
        assert!(is_readonly_op("export-svg login"));
        assert!(is_readonly_op("export-html login"));
        // engine-v0.1.6：设计系统提取（颜色/尺寸 token 用量分析）
        assert!(is_readonly_op("extract-design-system login"));
        // 模拟类：tap 与 0.2 手势 event（session_event，信封带 mbt）
        assert!(is_readonly_op("tap login 10 20"));
        assert!(is_readonly_op("event login long_press:80:82:800"));
        assert!(is_readonly_op("event login swipe:left"));
        // 变更类绝不入表：入表会导致走 load 管道而静默丢弃变更
        assert!(!is_readonly_op("fix login"));
        // constrain 是变更 op（0.1.6-fix/#19 起走 session_constrain 特判路由）——
        // 误入表会被只读分支拦下、canonical 变更被静默丢弃
        assert!(!is_readonly_op("constrain cs 居中"));
        assert!(!is_readonly_op("update login btn fill=#fff"));
        assert!(!is_readonly_op("state login btn pressed fill=#000"));
        assert!(!is_readonly_op("interact login btn tap navigate_to:lg"));
        assert!(!is_readonly_op("group login g1 a b"));
        assert!(!is_readonly_op("responsive login"));
        assert!(!is_readonly_op("token primary #FF0000"));
        assert!(!is_readonly_op(""));
        // engine-0.2.1 新面：只读命令（动画/原型测试/多 Agent 合并）入表；
        // variants 是混合面——只有 score 只读，fork/merge 必须走变更路径
        assert!(is_readonly_op("anim-presets"));
        assert!(is_readonly_op("anim-css btn fade_in"));
        assert!(is_readonly_op("protest login render"));
        assert!(is_readonly_op("collab-merge 1 a=fill:btn:#000:#111 b=gap:btn:8:16"));
        assert!(is_readonly_op("variants score"));
        assert!(!is_readonly_op("variants fork login v1,v2"));
        assert!(!is_readonly_op("variants merge v1 login"));
        assert!(!is_readonly_op("variants"));
    }

    /// 共享宿主实例：wasmtime 进程内承载 classic wasm（与生产 agent 同路）。
    /// wasm 产物编译期嵌入（缺失=编译失败），调用失败即回归必红。
    const ENGINE: EngineHost = EngineHost;

    /// 引擎 wasm 面契约：经 wasmtime 宿主驱动**真产物**——种子文档可承载 op、
    /// AgentGate 拒绝越界提交、canonical mbt 回传、组件快照非空。
    #[tokio::test]
    async fn wasm_engine_surface_contract() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();

        // 种子文档可承载变更 op（空文档会 mbt_no_visual_blocks——种子引导的前提）
        let r = ENGINE
            .call("apply_human_op", &seed_doc(SEED_BOARD, 390, 844), "template login wl 390 844")
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(true), "种子文档上的 template op 失败：{r}");
        assert!(r["mbt"].as_str().is_some_and(|m| m.contains("wl")), "apply 结果应含 canonical mbt");

        // AgentGate：明显越界的放置必须整体拒绝（双门语义仍在 wasm 面生效；
        // 业务拒绝信封原样透传为 Ok，ok:false 由本测试断言）
        let r = ENGINE
            .call("apply_agent_op", &seed_doc("ov", 390, 844), "place ov button huge - 380 806")
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(false), "AgentGate 应拒绝越界放置：{r}");

        // 组件快照（与前端画布同源）非空
        let comps = ENGINE.call("list_components", "", "").await.unwrap();
        assert!(
            comps["components"].as_array().is_some_and(|a| !a.is_empty()),
            "组件快照为空：{comps}"
        );
    }

    /// 引擎模板清单契约：提示词里的模板 id 集合必须与 wasm list_templates 完全一致。
    /// 提示词漏一个模板 → Agent 永远不会选它；多一个 → Agent 会猜不存在的 id。
    #[tokio::test]
    async fn template_ids_match_engine() {
        engine_ready().await;
        let out = ENGINE.call("list_templates", "", "").await.unwrap();
        let Some(arr) = out.as_array() else {
            panic!("list_templates 未返回数组（引擎契约回归）：{out}");
        };
        let _engine_gate = engine_test_gate();
        let mut engine_ids: Vec<String> = arr
            .iter()
            .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        engine_ids.sort();

        // 从提示词文本里抽出模板 id。ENGINE_TEMPLATES 的书写形式是 `id(中文名 尺寸)`，
        // 以空白/`|` 切词后每个词形如 `login(登录页)` 或 `web_landing(Web落地页`——
        // 取 `(` 之前的部分即为 id，不含 `(` 的词（尺寸、换行残片）自然被丢弃。
        // 不要改成按"首字母是否大写"过滤中文描述：那是靠大小写巧合成立的。
        let mut prompt_ids: Vec<String> = ENGINE_TEMPLATES
            .split(|c: char| c.is_whitespace() || c == '|')
            .filter_map(|tok| tok.split('(').next())
            .map(str::trim)
            .filter(|id| {
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
            .map(String::from)
            .collect();
        prompt_ids.sort();
        prompt_ids.dedup();

        assert_eq!(
            prompt_ids, engine_ids,
            "提示词模板清单与引擎 wasm 不一致（差集：左=提示词，右=引擎）"
        );
    }

    /// 双门模板债登记（moonviz#14）：14 个内置模板在**人类门**必须全过（欢迎页与
    /// 种子引导的产品承诺）；AgentGate 债清单登记「模板内容自带、过不了代理门」的 id。
    /// **0.1.5-fix-2 已修复 #14（4 项债全清）**——清单保持为空作哨兵：上游若再引入
    /// 自带债的模板，此测试会红并指名该 id（同 models.rs KNOWN_DIVERGENCES 模式）。
    #[tokio::test]
    async fn templates_human_gate_all_pass_agent_gate_debt_registry() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let out = ENGINE.call("list_templates", "", "").await.unwrap();
        let arr = out.as_array().expect("list_templates 未返回数组");
        let ids: Vec<String> = arr
            .iter()
            .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        assert!(!ids.is_empty());
        const AGENT_GATE_DEBT: &[&str] = &[];
        for id in &ids {
            let seed = seed_doc(SEED_BOARD, 24, 24);
            let human = ENGINE
                .call("apply_human_op", &seed, &format!("template {id} __t"))
                .await
                .unwrap();
            assert_eq!(
                human.get("ok"),
                Some(&json!(true)),
                "模板 {id} 人类门被拒——欢迎页/种子引导的产品承诺被破坏：{human}"
            );
            let agent = ENGINE
                .call("apply_agent_op", &seed, &format!("template {id} __t"))
                .await
                .unwrap();
            let agent_ok = agent.get("ok") == Some(&json!(true));
            let in_debt = AGENT_GATE_DEBT.contains(&id.as_str());
            assert_eq!(
                agent_ok, !in_debt,
                "模板 {id} 的 AgentGate 行为与债登记清单不符（agent_ok={agent_ok}）——\
                 若上游已修（agent_ok=true 的债模板），清空 AGENT_GATE_DEBT 并把种子引导换回 apply_agent_op；\
                 若是新模板自带债（agent_ok=false 且不在清单），把它的 id 加进 AGENT_GATE_DEBT"
            );
        }
    }

    /// 提示词不得再教 Agent 使用引擎 apply 路径会拒绝的 op。
    #[test]
    fn prompt_avoids_apply_rejected_ops() {
        // 独立 name op 仅存在于 CLI 直连面，apply 路径返回 mbt_operation_unsupported，
        // 提示词必须点名其替代用法；constrain 自 0.1.6-fix/#19 起经 session 路由
        // **可达**，提示词必须作为变更 op 教（含意图词表锚点——漏一个模型就永远不用）。
        // genUI 第一层契约（2026-10-27 审查）：generate 必须是建页默认路径——
        // 提示词丢了这一节，模型会退回手工 place 整页（重叠债的根源）。
        assert!(
            INSTRUCTIONS.contains("## Build loop — GENERATE FIRST (this is the default path)"),
            "提示词必须保留 GENERATE FIRST 建页策略（genUI 第一层）"
        );
        // 工具面：moonviz_op 的 description 必须把 generate 标注为整页首选（PREFERRED）
        let tools_json = serde_json::to_value(tools_typed()).expect("tools 序列化不可失败");
        let mv_desc = tools_json
            .as_array()
            .and_then(|a| {
                a.iter().find(|t| {
                    t.pointer("/function/name").and_then(|v| v.as_str()) == Some("moonviz_op")
                })
            })
            .and_then(|t| t.pointer("/function/description").and_then(|v| v.as_str()))
            .unwrap_or("");
        assert!(
            mv_desc.contains("generate (PREFERRED for whole pages"),
            "工具面必须把 generate 标注为整页首选（PREFERRED）"
        );
        for token in ["autofill <artboard>", "skipped[]"] {
            assert!(
                INSTRUCTIONS.contains(token),
                "generate 信封消费指引缺失：{token}——模型不知道要读信封补缺/救丢段"
            );
        }
        assert!(
            INSTRUCTIONS.contains("mbt_operation_unsupported"),
            "提示词必须告知 Agent 存在被引擎拒绝的 op"
        );
        assert!(
            INSTRUCTIONS.contains("update ... name=<id>"),
            "提示词必须点名 name op 的替代用法"
        );
        for token in ["constrain", "居中", "网格", "等间距", "LAYOUT INTENT ONLY"] {
            assert!(INSTRUCTIONS.contains(token), "提示词必须教 constrain 意图词表：{token}");
        }
        // 新语法必须在场
        for token in ["group", "align", "restyle", "interact", "state", "missing", "spec", "token", "export-html"] {
            assert!(INSTRUCTIONS.contains(token), "提示词缺少引擎能力：{token}");
        }
    }

    #[test]
    fn base_url_policy() {
        assert!(safe_base_url("https://api.deepseek.com").is_some());
        assert!(safe_base_url("").is_some());
        assert!(safe_base_url("http://localhost:11434/v1").is_some());
        assert!(safe_base_url("http://192.168.1.5:8000").is_some());
        assert!(safe_base_url("http://evil.example.com").is_none());
        // IP 精确段判定：私有段放行、公网 172.2/172.255 拒绝、DNS 前缀伪装拒绝
        assert!(safe_base_url("http://172.20.1.5:8000").is_some());
        assert!(safe_base_url("http://172.16.0.1").is_some());
        assert!(safe_base_url("http://172.31.255.255").is_some());
        assert!(safe_base_url("http://172.2.3.4").is_none());
        assert!(safe_base_url("http://172.255.0.1").is_none());
        assert!(safe_base_url("http://10.evil.com").is_none());
        assert!(safe_base_url("http://192.168.evil.com").is_none());
        assert!(safe_base_url("http://[::1]:11434").is_some());
        assert!(safe_base_url("ftp://x").is_none());
    }

    /// 引擎门测试串行化：wasmtime 宿主是**进程级常驻单例**，session 缓存计数
    /// （hits/misses）与 session_count_probe 的绝对值断言要求各测试从已知状态
    /// 开始（hard_reset 后串行执行）。锁只包引擎门测试体，非引擎测试
    /// （方言表/协议/模型快照等纯单测）不受影响、照常并行。
    pub(crate) static ENGINE_TEST_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    pub(crate) fn engine_test_gate() -> std::sync::MutexGuard<'static, ()> {
        ENGINE_TEST_GATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 引擎（wasmtime 宿主 × 编译期嵌入的真 wasm 产物）可用性门。
    /// **失败即 panic，无跳过路径**——产物随二进制嵌入不存在"缺失"，
    /// 宿主/编解码损坏是回归不是环境缺失，静默跳过会把真回归伪装成绿灯
    /// （变异实验实证过这一掩蔽路径）。
    async fn engine_ready() {
        match ENGINE.call("version_info", "", "").await {
            Ok(v) if v.get("ok") == Some(&json!(true)) => {}
            bad => panic!("wasm 引擎不可用（嵌入产物损坏或宿主编解码回归，这是回归不是环境缺失）：{bad:?}"),
        }
    }

    /// 端到端 back 任务测试：mock OpenAI 端点（脚本化两轮 tool_calls）× 真实 wasm 引擎。
    /// 覆盖：空项目种子引导 → apply-op → 终态总结 → canonical mbt 契约。
    #[tokio::test]
    async fn agent_loop_with_mock_llm_and_real_engine() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // mock /chat/completions：第 1 轮返回 bootstrap 工具调用，第 2 轮返回总结
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mock = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // 无限 accept：审查层（REVIEW_STEPS）会在总结轮后再发审查请求，
            // 固定轮数的 mock 会在第三轮断连（llm_request_failed 假失败）。
            // 首轮返回 tool_call，其后一律返回纯文本总结——审查轮自然收尾。
            let mut served = false;
            loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            // 读完整 HTTP 请求（header + body）
            let mut raw = Vec::new();
            let mut chunk = [0u8; 16384];
            loop {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 { break; }
                raw.extend_from_slice(&chunk[..n]);
                let s = String::from_utf8_lossy(&raw).into_owned();
                if let Some(pos) = s.find("\r\n\r\n") {
                    let body_start = pos + 4;
                    if let Some(len) = s
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                        .and_then(|v| v.parse::<usize>().ok())
                    {
                        if raw.len() >= body_start + len { break; }
                    }
                }
            }
            let req = String::from_utf8_lossy(&raw).into_owned();
            assert!(req.contains("/chat/completions"), "请求路径错误");
            assert!(req.contains("\"tools\""), "请求缺少工具定义");
            let body = if !served {
                served = true;
                serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "moonviz_op",
                         "arguments": "{\"op\": \"template login lg\"}"}}
                    ]}}]
                })
            } else {
                serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "已创建登录页 lg（390×844）。"}}]
                })
            };
            let body = serde_json::to_string(&body).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let out = run(
            &ENGINE,
            "建一个登录页",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto" ,
            None,
        )
        .await;
        // mock 是无限 accept 循环（审查层会在总结后追加请求），abort 收尾
        mock.abort();
        let _ = mock.await;

        assert_eq!(out["ok"], json!(true), "agent 应成功: {out}");
        assert_eq!(out["stopReason"], json!("done"));
        assert_eq!(
            out["ops"],
            json!(["template login lg", "fix lg"]),
            "ops 应含 template + 收尾审查的确定性 fix"
        );
        assert_eq!(out["text"], json!("已创建登录页 lg（390×844）。"));
        let mbt = b64_decode(out["mbt_b64"].as_str().unwrap()).unwrap();
        assert!(mbt.contains("lg"), "canonical mbt 应含画板 lg");
        assert!(out["render"]["artboards"].is_array(), "render 应含 artboards");
    }

    /// 步数耗尽路径必须显式发出轨迹终态事件（done + stopReason=max_turns）——
    /// 此前该路径零事件，前端时间线无法分辨运行是否结束、正常还是异常
    /// （2026-10-11 用户反馈）。mock 恒回 tool_calls，永不给文本总结：run_with_steps
    /// 的 max_steps 会被 clamp 到最小 50（MAX_STEPS_MIN），循环恰好发 50 次请求后
    /// break——轮数给 64 留余量，多余轮次无人消费（mock.abort() 收尾）。
    #[tokio::test]
    async fn agent_max_turns_emits_terminal_trace_event() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let tool_call_round = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "moonviz_op",
                 "arguments": "{\"op\": \"template login lg\"}"}}
            ]}}]
        });
        let (port, mock, _bodies) =
            spawn_mock_llm(std::iter::repeat(tool_call_round).take(64).collect()).await;
        let events: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
        let progress = |v: Value| {
            if let Ok(mut ev) = events.lock() {
                ev.push(v);
            }
        };
        let out = run_with_steps(
            &ENGINE,
            "建一个登录页",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto",
            Some(&progress),
            3,
        )
        .await;
        mock.abort();
        let _ = mock.await;
        assert_eq!(out["stopReason"], json!("max_turns"));
        let ev = events.lock().unwrap();
        let term = ev
            .iter()
            .find(|e| e["type"] == json!("done"))
            .expect("轨迹缺 done 终态事件——步数耗尽路径在时间线上静默");
        assert_eq!(term["stopReason"], json!("max_turns"));
        assert_eq!(term["ops"], out["ops"].as_array().map(|a| json!(a.len())).unwrap_or(json!(0)));
    }

    /// 收尾审查已入场后步数耗尽：主体构建已被模型宣告完成（审查只在终态文本后
    /// 注入），此时必须按 done 收尾，而不是红色 max_turns——否则用户看到
    /// 「步数耗尽」会以为交付失败，实际原型完整且已保留。
    #[tokio::test]
    async fn review_budget_exhaustion_reports_done_not_max_turns() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let tool_call_round = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "moonviz_op",
                 "arguments": "{\"op\": \"template login lg\"}"}}
            ]}}]
        });
        let final_text_round = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "已完成登录页 lg。"}}]
        });
        // 第 1 轮落一个 op；第 2 轮模型宣告完成 → 触发收尾审查（step 跳到 max-48）；
        // 之后一直调工具直到预算耗尽 → 走「审查耗尽按 done」分支。
        let mut rounds = vec![tool_call_round.clone(), final_text_round];
        rounds.extend(std::iter::repeat(tool_call_round).take(70));
        let (port, mock, _bodies) = spawn_mock_llm(rounds).await;
        let events: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
        let progress = |v: Value| {
            if let Ok(mut ev) = events.lock() {
                ev.push(v);
            }
        };
        let out = run_with_steps(
            &ENGINE,
            "建一个登录页",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto",
            Some(&progress),
            60,
        )
        .await;
        mock.abort();
        let _ = mock.await;
        assert_eq!(out["stopReason"], json!("done"), "审查耗尽应按 done 收尾：{out}");
        assert!(
            out["text"].as_str().is_some_and(|t| t.contains("审查阶段步数用尽")),
            "应如实说明审查阶段步数用尽：{out}"
        );
        assert!(out["ops"].as_array().is_some_and(|a| !a.is_empty()), "已提交 op 必须保留：{out}");
        let ev = events.lock().unwrap();
        let term = ev.iter().find(|e| e["type"] == json!("done")).expect("缺 done 终态事件");
        assert_eq!(term["stopReason"], json!("done"), "终态事件也必须是 done：{term}");
    }

    /// 可复用 mock LLM：按顺序回放脚本化响应体，读完整请求后返回。
    /// mock OpenAI/Anthropic 端点：按 rounds 依次返回预设响应体，
    /// 同时把每轮收到的**请求行 + 请求体**捕获进 bodies（测试可断言 URL 路径与线上形态）。
    async fn spawn_mock_llm(
        rounds: Vec<Value>,
    ) -> (
        u16,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bodies_w = bodies.clone();
        let handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut rounds = rounds.into_iter();
            let mut poisoned = false;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { eprintln!("[mock] accept ended"); break };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 16384];
                loop {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&chunk[..n]);
                            let s = String::from_utf8_lossy(&raw).into_owned();
                            if let Some(pos) = s.find("\r\n\r\n") {
                                let body_start = pos + 4;
                                match s
                                    .lines()
                                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                                    .and_then(|v| v.parse::<usize>().ok())
                                {
                                    // 有 body：等收齐（POST）
                                    Some(len) => { if raw.len() >= body_start + len { break; } }
                                    // 无 body（GET，如 list_models）：header 读完即响应
                                    None => break,
                                }
                            }
                        }
                    }
                }
                // 捕获请求行 + 请求体（路径与线上形态断言都需要）
                let s = String::from_utf8_lossy(&raw).into_owned();
                let req_line = s.lines().next().unwrap_or("").to_string();
                if let Some(pos) = s.find("\r\n\r\n") {
                    bodies_w
                        .lock()
                        .unwrap()
                        .push(format!("{req_line}\n{}", &s[pos + 4..]));
                }
                // 队列耗尽后的额外请求（收尾审查轮）：返回兜底纯文本响应——
                // 模拟"模型回答但不再调工具"，让审查轮自然收尾而非断连报错。
                // 按请求行分协议（Anthropic 测试与 OpenAI 共用此 mock）：
                // OpenAI 形状过 Anthropic 归一化会碎（无 content 块数组）。
                let anthropic = req_line.contains("/v1/messages");
                // 毒丸轮（Value::Null）：断连并**保持失联**——chat_once_with_retry
                // 会重试 4 次，一次性毒丸会被第 2 次重试的兜底响应洗成成功
                let body = if poisoned {
                    drop(sock);
                    continue;
                } else {
                    match rounds.next() {
                        Some(b) if b.is_null() => {
                            poisoned = true;
                            drop(sock);
                            continue;
                        }
                        Some(b) => b,
                        None => {
                            if anthropic {
                                serde_json::json!({
                                    "content": [{"type": "text",
                                        "text": "[收尾审查] 已复核需求实现、交互连线与视觉债，无补充修改。"}],
                                    "stop_reason": "end_turn"
                                })
                            } else {
                                serde_json::json!({
                                    "choices": [{"message": {"role": "assistant",
                                        "content": "[收尾审查] 已复核需求实现、交互连线与视觉债，无补充修改。"}}]
                                })
                            }
                        }
                    }
                };
                let body_str = serde_json::to_string(&body).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (port, handle, bodies)
    }

    /// SSE 流式 mock：每个 round 是**SSE data 载荷字符串数组**（原样包装成
    /// `data: <行>\n\n` + 结尾 [DONE]），供流式传输测试精确控制增量切片
    /// （包括转义序列中间切断）。
    async fn spawn_mock_llm_sse(rounds: Vec<Vec<String>>) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut rounds = rounds.into_iter();
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 16384];
                loop {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&chunk[..n]);
                            let s = String::from_utf8_lossy(&raw).into_owned();
                            if s.contains("\r\n\r\n") {
                                break; // POST：头读齐即应答（不校验 content-length）
                            }
                        }
                    }
                }
                let payloads = rounds.next().unwrap_or_default();
                let mut body = String::new();
                for p in payloads {
                    body.push_str(&format!("data: {p}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (port, handle)
    }

    /// 文档阶段流式端到端：thinking_delta / doc_delta 增量事件必须发出且
    /// 拼接后与完整内容逐字一致——尤其 markdown 的 JSON 转义在**转义序列
    /// 中间**被切片切断时（`# 标题\` | `n...`），提取器必须停住等下一片，
    /// 不能把半个转义当正文漏出去。响应重组装形状与非流式一致（主循环零改动）。
    /// both 模式（2026-10-27 用户要求）：同轮两次 write_doc（prd+ui）齐了才收工，
    /// 信封带回两份；只交一份不满足——继续等，文本收尾则 doc_not_written 且
    /// 已写出的部分随 docs 交回（前端 partialDocs 保留路径）。
    #[tokio::test]
    async fn doc_phase_both_mode_requires_both_docs() {
        let args = |kind: &str, md: &str| {
            format!("{{\"kind\": \"{}\", \"markdown\": \"{}\"}}", kind, md)
        };
        let (port, mock, _bodies) = spawn_mock_llm(vec![serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "write_doc",
                     "arguments": args("prd", "# 测试 PRD\\n\\n页面清单齐备。")}},
                    {"id": "c2", "type": "function", "function": {"name": "write_doc",
                     "arguments": args("ui", "# UI 设计文档\\n\\n令牌与逐页布局齐备。")}},
                ]}}]
        })]).await;
        let out = run_with_mode(
            &ENGINE, "写 PRD 和 UI 文档", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port}"), "auto", None, 30, Some("both"), None,
        ).await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(
            out.pointer("/docs/prd").and_then(|v| v.as_str()),
            Some("# 测试 PRD\n\n页面清单齐备。"),
            "prd 必须在信封: {out}"
        );
        assert_eq!(
            out.pointer("/docs/ui").and_then(|v| v.as_str()),
            Some("# UI 设计文档\n\n令牌与逐页布局齐备。"),
            "ui 必须在信封: {out}"
        );
        // 只交一份：不满足 → 文本收尾时 doc_not_written，部分随 docs 交回
        let (port2, mock2, _bodies2) = spawn_mock_llm(vec![
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null,
                    "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "write_doc",
                     "arguments": args("prd", "# 只有 PRD")}}]}}]
            }),
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "写完了。"}}]}),
        ])
        .await;
        let out2 = run_with_mode(
            &ENGINE, "写两份文档", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port2}"), "auto", None, 30, Some("both"), None,
        ).await;
        mock2.abort();
        assert_eq!(out2["ok"], json!(false), "{out2}");
        assert_eq!(out2["error"], json!("doc_not_written"), "{out2}");
        assert_eq!(
            out2.pointer("/docs/prd").and_then(|v| v.as_str()),
            Some("# 只有 PRD"),
            "部分产出的 prd 必须随失败信封交回: {out2}"
        );
        assert!(
            out2.pointer("/docs/ui").is_none(),
            "未写出的 ui 不得凭空出现: {out2}"
        );
    }

    #[tokio::test]
    async fn doc_phase_streams_thinking_and_doc_deltas() {
        // 完整 markdown（JSON 转义后）：# 标题\n\n第二段落
        let md_plain = "# 标题\n\n第二段落";
        // args 全串：{"kind": "prd", "markdown": "# 标题\n\n第二段落"}
        // 切片 A 止于孤反斜杠（转义 \n 的前半），B 从 'n' 续——中途断escape
        let frag_a = "{\"kind\": \"prd\", \"markdown\": \"# 标题\\";
        let frag_b = "n\\n第二段落\"}";
        let (port, mock) = spawn_mock_llm_sse(vec![vec![
            serde_json::json!({"choices":[{"delta":{"role":"assistant"}}]}).to_string(),
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"先想五页结构。"}}]}).to_string(),
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"再写正文。"}}]}).to_string(),
            serde_json::json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":"write_doc","arguments":frag_a}}]}}]}).to_string(),
            serde_json::json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":frag_b}}]}}]}).to_string(),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
        ]])
        .await;
        let events: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let ev2 = events.clone();
        let progress = move |v: Value| ev2.lock().unwrap().push(v);
        let out = run_with_mode(
            &ENGINE, "写一份 PRD", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port}"), "auto", Some(&progress), 30, Some("prd"), None,
        ).await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["stopReason"], json!("done"));
        assert_eq!(
            out.pointer("/docs/prd").and_then(|v| v.as_str()),
            Some(md_plain),
            "重组装后的文档必须与非流式逐字一致: {out}"
        );
        let evs = events.lock().unwrap();
        // 思考增量拼接 == 完整思考（且没有整段 assistant_thinking 重发）
        let think: String = evs
            .iter()
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("thinking_delta"))
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect();
        assert_eq!(think, "先想五页结构。再写正文。", "{evs:?}");
        assert!(
            !evs.iter().any(|v| v.get("type").and_then(|t| t.as_str()) == Some("assistant_thinking")),
            "流式回合不得再整段重发思考: {evs:?}"
        );
        // 文档增量拼接 == 完整 markdown（转义跨片不得漏半截）
        let doc: String = evs
            .iter()
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("doc_delta"))
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect();
        assert_eq!(doc, md_plain, "doc_delta 拼接必须逐字一致: {evs:?}");
        // doc_written 终态照发（前端以它收口）
        assert!(
            evs.iter().any(|v| v.get("type").and_then(|t| t.as_str()) == Some("doc_written")),
            "doc_written 必须照发: {evs:?}"
        );
        drop(evs);
    }

    /// Anthropic 协议端到端（多轮 + 线上形态断言）：mock 返回 Messages 形态的
    /// tool_use 块，base_url 带 /anthropic 触发协议探测。除跑通全链路外，
    /// 断言**发出去的请求**：URL 路径（无双 /v1）、budget<max_tokens、
    /// system 提取、连续 tool 消息批处理为单条 user 消息、tool_call id 往返。
    #[tokio::test]
    async fn agent_loop_anthropic_protocol_with_mock_llm_and_real_engine() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 第一轮：同消息两个 tool_use（触发两 tool 结果的批处理路径）
        // 第二轮：单个 tool_use；第三轮：文本总结
        let (port, mock, bodies) = spawn_mock_llm(vec![
            serde_json::json!({
                "content": [
                    {"type": "tool_use", "id": "tu1", "name": "moonviz_op",
                     "input": {"op": "template login rt"}},
                    {"type": "tool_use", "id": "tu2", "name": "moonviz_op",
                     "input": {"op": "theme dark"}}
                ],
                "stop_reason": "tool_use"
            }),
            serde_json::json!({
                "content": [
                    {"type": "tool_use", "id": "tu3", "name": "read_mbt", "input": {}}
                ],
                "stop_reason": "tool_use"
            }),
            serde_json::json!({
                "content": [{"type": "text", "text": "已建好登录页 rt。"}],
                "stop_reason": "end_turn"
            }),
        ])
        .await;
        let out = run(
            &ENGINE,
            "建一个登录页并切换主题",
            None,
            "sk-test",
            "MiniMax-M3",
            &format!("http://127.0.0.1:{port}/anthropic/v1"),
            "high",
            None,
        )
        .await;
        mock.abort();

        // ---- 结果契约 ----
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(
            out["ops"],
            json!(["template login rt", "theme dark", "fix rt"]),
            "两个 tool_use 归一化执行 + 收尾审查的确定性 fix"
        );
        assert_eq!(out["stopReason"], json!("done"));
        assert_eq!(
            out["text"],
            json!("[收尾审查] 已复核需求实现、交互连线与视觉债，无补充修改。"),
            "总结轮后进入审查，末轮文本是 mock 的审查兜底响应"
        );
        let mbt = b64_decode(out["mbt_b64"].as_str().unwrap()).unwrap();
        assert!(mbt.contains("rt"), "canonical mbt 应含画板 rt");

        // ---- 线上形态断言（mock 捕获的真实请求）----
        let bs = bodies.lock().unwrap();
        assert_eq!(bs.len(), 4, "3 轮脚本 + 1 轮收尾审查，实际 {}", bs.len());

        // 1) URL：POST /anthropic/v1/messages——恰好一个 /v1（双 /v1 拼装回归锁）
        assert!(
            bs[0].starts_with("POST /anthropic/v1/messages "),
            "Anthropic 请求路径错误：{}",
            bs[0].lines().next().unwrap_or("")
        );

        let b1: Value = serde_json::from_str(bs[0].lines().nth(1).unwrap_or("{}")).unwrap();
        // 2) system 提取为顶层字段，messages 内无 system 角色
        assert!(b1.get("system").and_then(|v| v.as_str()).is_some(), "system 应在顶层");
        let msgs = b1["messages"].as_array().unwrap();
        assert!(
            !msgs.iter().any(|m| m.get("role").and_then(|r| r.as_str()) == Some("system")),
            "messages 内不应有 system 角色"
        );
        // 3) thinking.budget_tokens < max_tokens（Anthropic 硬约束）+ high 档预算值
        let budget = b1["thinking"]["budget_tokens"].as_u64().expect("thinking.budget_tokens");
        let max_tokens = b1["max_tokens"].as_u64().expect("max_tokens");
        assert_eq!(budget, 16384, "high 档应为 16384");
        assert!(budget < max_tokens, "budget {budget} 必须小于 max_tokens {max_tokens}");

        // 4) 第二轮请求：两个 tool 结果必须批处理进**单条** user 消息，id 原样往返
        let b2: Value = serde_json::from_str(bs[1].lines().nth(1).unwrap_or("{}")).unwrap();
        let msgs2 = b2["messages"].as_array().unwrap();
        let tool_user_msgs: Vec<&Value> = msgs2
            .iter()
            .filter(|m| {
                m.get("role").and_then(|r| r.as_str()) == Some("user")
                    && m.get("content")
                        .and_then(|c| c.as_array())
                        .is_some_and(|a| a.iter().any(|blk| blk.get("type").and_then(|t| t.as_str()) == Some("tool_result")))
            })
            .collect();
        assert_eq!(tool_user_msgs.len(), 1, "连续 tool 消息必须批处理为单条 user 消息");
        let blocks = tool_user_msgs[0]["content"].as_array().unwrap();
        let ids: Vec<&str> = blocks
            .iter()
            .filter_map(|blk| blk.get("tool_use_id").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(ids, vec!["tu1", "tu2"], "tool_call id 必须原样往返");
        // assistant 消息里应有两个 tool_use 块（归一化→转换的往返锁）
        let asst = msgs2
            .iter()
            .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
            .expect("应有 assistant 消息");
        let tu: Vec<&str> = asst["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|blk| blk.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
            .filter_map(|blk| blk.get("id").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(tu, vec!["tu1", "tu2"], "assistant 消息应含两个 tool_use 块");
    }

    /// 只读 op 端到端：Agent 调用 `lint wl` → moonviz_op 路由到 session API →
    /// 结果含检视输出（不再是 wasm_engine_readonly_unavailable 硬拦）。
    /// 断言第二轮请求的消息历史里带着 lint 的 tool 结果（session 面真被打通）。
    #[tokio::test]
    async fn agent_loop_readonly_op_via_session_api() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let (port, mock, bodies) = spawn_mock_llm(vec![
            // 第一轮：bootstrap 建板 + 一个只读 lint（同一消息两个 tool_use）
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"template login wl\"}"}},
                    {"id": "c2", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"lint wl\"}"}}
                ]}}]
            }),
            // 第二轮：文本总结
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "已建板并完成 lint。"}}]
            }),
        ])
        .await;
        let out = run(
            &ENGINE,
            "建登录页并 lint",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto",
            None,
        )
        .await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(
            out["ops"],
            json!(["template login wl", "lint wl", "fix wl"]),
            "只读 op 应被记录并执行（末位是收尾审查的确定性 fix）"
        );
        assert_eq!(out["stopReason"], json!("done"));
        // 第二轮请求的历史里必须带着 lint 的 tool 结果（session 面真被打通：
        // 若是硬拦，tool 结果会是 wasm_engine_readonly_unavailable 错误）
        let bs = bodies.lock().unwrap();
        assert!(bs.len() >= 2, "应有 2 轮请求");
        let second = &bs[1];
        // tool 结果在请求体里是转义 JSON 字符串（\"op\":\"lint wl\"），
        // 搜明文 "lint wl" 即可（转义不影响子串匹配）
        assert!(
            second.contains("lint wl"),
            "第二轮请求未含 lint 的 tool 结果：{}",
            &second[..second.len().min(400)]
        );
        assert!(
            !second.contains("unavailable"),
            "只读 op 仍被拦为不可用（session 路由未生效）：{}",
            &second[..second.len().min(400)]
        );
    }

    /// 取消能力（2026-10-31 用户要求）：取消标志置位后，run 不得发起任何
    /// LLM 请求，立即以 stopReason=cancelled 返回——已完成部分保留。
    #[tokio::test]
    async fn cancel_flag_stops_run_before_llm_call() {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (port, mock, bodies) = spawn_mock_llm(vec![serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "不应被调用"}}]
        })]).await;
        let out = run_with_mode(
            &ENGINE, "建登录页", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port}"), "auto", None, 30, None,
            Some(&cancel),
        ).await;
        mock.abort();
        assert_eq!(out["stopReason"], json!("cancelled"), "{out}");
        assert_eq!(bodies.lock().unwrap().len(), 0, "取消后不得发起 LLM 请求");
        // 零提交：ok=false 且 error=cancelled（诚实区分于静默成功）
        assert_eq!(out["ok"], json!(false), "{out}");
        assert_eq!(out["error"], json!("cancelled"), "{out}");
    }

    /// 思考轨迹契约（2026-10-26 起文档阶段、2026-10-27 起全模式）：模型的思考
    /// （reasoning_content；Anthropic 侧经 normalize 的 thinking 块同理）必须以
    /// assistant_thinking 事件**完整**下发——轨迹面板要能读到全量思考。
    /// 流式端点则走 thinking_delta 增量（另一个测试覆盖）。
    #[tokio::test]
    async fn doc_phase_emits_assistant_thinking_events() {
        // ── doc 模式：write_doc 不碰 wasm，无需引擎就绪 ──
        let (port, mock, _bodies) = spawn_mock_llm(vec![serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "reasoning_content": "思考：先定页面清单（首页/详情/订单/我的/设置），再逐页写职责。",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "write_doc",
                 "arguments": "{\"kind\": \"prd\", \"markdown\": \"# 测试 PRD\\n\\n## 页面清单\\n首页/详情/订单/我的/设置，各自职责如上。\"}"}}]}}]
        })]).await;
        let events: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let ev2 = events.clone();
        let progress = move |v: Value| ev2.lock().unwrap().push(v);
        let out = run_with_mode(
            &ENGINE, "写一份 PRD", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port}"), "auto", Some(&progress), 30, Some("prd"),
         None,
    ).await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["stopReason"], json!("done"));
        let evs = events.lock().unwrap();
        let thinks: Vec<&str> = evs.iter()
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("assistant_thinking"))
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect();
        assert_eq!(
            thinks,
            vec!["思考：先定页面清单（首页/详情/订单/我的/设置），再逐页写职责。"],
            "doc 模式必须完整下发思考事件: {evs:?}"
        );
        drop(evs);
        // ── 画布模式：思考**同样进轨迹**（2026-10-27 用户要求——建画布 agent 的
        // 轨迹也要显示思考逻辑与完整输出流程；非流式 mock 走整段 assistant_thinking，
        // 流式端点走 thinking_delta 增量）──
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let (port2, mock2, _bodies2) = spawn_mock_llm(vec![
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null,
                    "reasoning_content": "画布阶段的思考同样进轨迹。",
                    "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"template login wl\"}"}}]}}]
            }),
            serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "已建板。"}}]}),
        ]).await;
        let events2: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let ev3 = events2.clone();
        let progress2 = move |v: Value| ev3.lock().unwrap().push(v);
        let out2 = run_with_mode(
            &ENGINE, "建一个登录页", None, "sk-test", "mock-model",
            &format!("http://127.0.0.1:{port2}"), "auto", Some(&progress2), 30, None,
         None,
    ).await;
        mock2.abort();
        assert_eq!(out2["ok"], json!(true), "{out2}");
        let evs2 = events2.lock().unwrap();
        let thinks2: Vec<&str> = evs2.iter()
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("assistant_thinking"))
            .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
            .collect();
        assert_eq!(
            thinks2,
            vec!["画布阶段的思考同样进轨迹。"],
            "画布模式的思考必须进轨迹: {evs2:?}"
        );
    }

    /// engine-v0.1.6 / 上游 #18：place 支持 [w] [h] 位置参数且门在**最终 bbox** 评估——
    /// 「默认尺寸撞兄弟 + 马上 update 修正」的中间态拒绝形态（真实 run 111 次拒绝的
    /// 根因）整类消除。锚定：默认尺寸相交被拒、带最终尺寸一次过门。
    #[tokio::test]
    async fn place_final_size_gate_evaluates_final_bbox() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let base = seed_doc("ps", 390, 844);
        let r1 = ENGINE.call("apply_agent_op", &base, "place ps button b1 - 150 20").await.unwrap();
        assert_eq!(r1.get("ok"), Some(&json!(true)), "首个 place 应通过：{r1}");
        let doc1 = r1.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传");
        // 同位置默认尺寸（rect 默认 200×100）与 b1 相交 → AgentGate 拒绝（中间态拒绝语义不变）
        let r2 = ENGINE.call("apply_agent_op", doc1, "place ps rect bg2 - 120 50").await.unwrap();
        assert!(
            r2.get("ok") == Some(&json!(false))
                && r2.get("error").map(|e| e.to_string().contains("mbt_gate_block")).unwrap_or(false),
            "默认尺寸相交必须仍被拒（门语义不变）：{r2}"
        );
        // 带最终尺寸 [w] [h] → 一步过门（不再需要 reject+update 两次往返）
        let r3 = ENGINE.call("apply_agent_op", doc1, "place ps rect bg2 - 120 80 150 30").await.unwrap();
        assert_eq!(r3.get("ok"), Some(&json!(true)), "最终尺寸应一次过门：{r3}");
        let doc3 = r3.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传");
        // 几何精确落盘：bg2 的 w/h 是 fixed(150)/fixed(30) 而非组件默认
        assert!(doc3.contains("id=\"bg2\""), "节点落盘");
        let bg2_line = doc3.lines().find(|l| l.contains("id=\"bg2\"")).expect("bg2 声明行");
        assert!(bg2_line.contains("width=@decl.fixed(150)") && bg2_line.contains("height=@decl.fixed(30)"),
            "最终尺寸必须精确落盘：{bg2_line}");
    }

    /// engine-v0.1.6：extract-design-system 经 agent 只读路由（session API）可达——
    /// 结果含 token 用量分析（summary/color_tokens），第二轮请求历史里可验证。
    #[tokio::test]
    async fn extract_design_system_via_session_route() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let (port, mock, bodies) = spawn_mock_llm(vec![
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"template login ds\"}"}},
                    {"id": "c2", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"extract-design-system ds\"}"}}
                ]}}]
            }),
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "已提取设计系统。"}}]
            }),
        ])
        .await;
        let out = run(
            &ENGINE,
            "建登录页并提取设计系统",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto",
            None,
        )
        .await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(
            out["ops"],
            json!(["template login ds", "extract-design-system ds", "fix ds"]),
            "只读新 op 应被记录并执行（末位是收尾审查的确定性 fix）"
        );
        let bs = bodies.lock().unwrap();
        assert!(bs.len() >= 2, "应有 2 轮请求");
        let second = &bs[1];
        assert!(
            second.contains("color_tokens") && second.contains("total_colors"),
            "第二轮请求应含 extract-design-system 的 token 用量分析结果"
        );
    }

    /// 0.1.6-fix/#19：constrain 经 session 路由可达，成功信封带 canonical；
    /// 键前移实证（constrain 后同 canonical 的变更 op 必须命中暖会话，而非弃缓存
    /// 重开）；cannot_parse 错误信封自带意图词表（#17 错误即文档）原样透传。
    #[tokio::test]
    async fn constrain_session_route_and_key_advance() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let d0 = ENGINE
            .call("apply_agent_op", &seed_doc("cs", 390, 844), "template login cs")
            .await
            .unwrap();
        let doc0 = d0.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传");
        let r = ENGINE.call("session_constrain", doc0, "cs 居中").await.unwrap();
        assert_eq!(r.get("ok"), Some(&json!(true)), "{r}");
        let doc1 = r
            .get("mbt")
            .and_then(|v| v.as_str())
            .expect("0.1.6-fix/#19：constrain 成功信封必须带 canonical（键前移原料）");
        let stats0 = ENGINE.call("session_cache_stats", "", "").await.unwrap();
        let upd = ENGINE
            .call("session_apply_agent", doc1, "update cs welcome_title text=\"AfterConstrain\"")
            .await
            .unwrap();
        assert_eq!(upd.get("ok"), Some(&json!(true)), "{upd}");
        let stats1 = ENGINE.call("session_cache_stats", "", "").await.unwrap();
        assert!(
            stats1.get("hits").and_then(|v| v.as_u64()).unwrap_or(0)
                > stats0.get("hits").and_then(|v| v.as_u64()).unwrap_or(0),
            "constrain 后同 canonical 的变更 op 应命中暖会话（若仍弃缓存则此断言红）：{stats0} → {stats1}"
        );
        let bad = ENGINE.call("session_constrain", doc1, "cs 乱写的意图").await.unwrap();
        let err = bad.get("error").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            bad.get("ok") == Some(&json!(false)) && err.contains("cannot_parse") && err.contains("居中"),
            "cannot_parse 错误必须带意图词表：{bad}"
        );
    }

    /// rebase 必须认识 session-only 动词（generate / constrain）。
    /// `session_apply_agent` 会以 mbt_operation_unsupported 拒绝它们；若不分流，
    /// 用户在 agent 跑动期间做任何人类编辑，rebase 就会把本次 run 的所有 generate
    /// 记为 skipped —— 而 generate 是建页主路径，等于原型几乎空白（静默丢数据）。
    #[tokio::test]
    async fn rebase_replays_generate_and_constrain() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 人类先建一块板（模拟 run 起点）
        let d0 = ENGINE
            .call("apply_agent_op", &seed_doc("rb2", 390, 844), "template login rb2")
            .await
            .unwrap();
        let doc0 = d0.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传").to_string();
        // 「人类」在 run 期间又挪了一个节点（触发前端 rebase 判定）
        let latest = ENGINE
            .call("apply_agent_op", &doc0, "move rb2 welcome_title 20 700")
            .await
            .unwrap()
            .get("mbt")
            .and_then(|v| v.as_str())
            .expect("canonical 回传")
            .to_string();
        // run 的 op 流里全是 generate（新主路径，含 #24 spec）+ 一条 constrain
        let ops = vec![
            format!("generate 首页 列表 as home spec={TEST_SPEC}"),
            format!("generate 个人主页 as profile spec={TEST_SPEC}"),
            "constrain rb2 居中".to_string(),
        ];
        let out = rebase_ops(&ENGINE, &latest, &ops).await;
        assert_eq!(out["ok"], json!(true), "{out}");
        let applied = out["applied"].as_array().expect("applied 数组");
        let skipped = out["skipped"].as_array().expect("skipped 数组");
        assert_eq!(
            applied.len(), ops.len(),
            "generate/constrain 都是 session-only 动词，rebase 必须分流重放（skipped={skipped:?}）"
        );
        assert!(skipped.is_empty(), "不应有任何 op 被跳过：{skipped:?}");
        let canon = b64_decode(out["mbt_b64"].as_str().unwrap()).unwrap();
        assert!(canon.contains("moonviz:artboard home"), "generate 的页必须落地");
        assert!(canon.contains("moonviz:artboard profile"), "第二页必须落地");
        // 人类编辑也保住了（rebase 的前提）
        assert!(canon.contains("y=700") || canon.contains("y=700,"), "人类挪动的节点位置应保留");
    }

    /// 终态 rebase（docs/agent-rebase.md 方案 C）：人类编辑推进文档后，run 的变更
    /// op 流重放到最新 canonical——保住人类编辑；无冲突 op 应用；与新布局冲突的 op
    /// 被门拒跳过并保留错误原文；只读 op 过滤不进重放流。
    #[tokio::test]
    async fn rebase_ops_replays_onto_latest_and_skips_conflicts() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let d0 = ENGINE
            .call("apply_agent_op", &seed_doc("rb", 390, 844), "template login rb")
            .await
            .unwrap();
        let doc0 = d0.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传");
        // 「人类」在 run 期间推进了文档：把 welcome_title 挪到画布下方空白区
        // （run 终态不知道这件事；坐标避开 logo/email_input 等既有节点）
        let dh = ENGINE
            .call("apply_agent_op", doc0, "move rb welcome_title 20 700")
            .await
            .unwrap();
        let latest = dh.get("mbt").and_then(|v| v.as_str()).expect("canonical 回传");
        let ops = vec![
            "update rb welcome_title text=\"Rebased\"".to_string(),
            // 干净落点（welcome_title 已被人类挪到 y700-736，其余节点 ≤y660）
            "place rb rect rb_extra - 20 760 150 30".to_string(),
            // 与 email_input 部分相交 → no_sibling_overlap 拒绝 → 跳过。
            // 注意：**完全同框**会触发全包含豁免反而过门（#15 语义），样本必须取部分相交
            "place rb rect ov - 30 350 342 52".to_string(),
            "lint rb".to_string(),
        ];
        let out = rebase_ops(&ENGINE, latest, &ops).await;
        assert_eq!(out["ok"], json!(true), "{out}");
        let applied = out["applied"].as_array().expect("applied 数组");
        let skipped = out["skipped"].as_array().expect("skipped 数组");
        assert_eq!(applied.len(), 2, "文本更新与无冲突放置应重放：{out}");
        assert_eq!(skipped.len(), 1, "重叠放置应被门拒跳过：{out}");
        assert!(
            skipped[0]["error"].as_str().unwrap_or("").contains("mbt_gate_block"),
            "skipped 必须保留引擎错误原文：{out}"
        );
        assert!(
            !out.to_string().contains("\"lint rb\""),
            "只读 op 不得进重放流（applied/skipped 均不应出现）：{out}"
        );
        let rebased = b64_decode(out["mbt_b64"].as_str().expect("mbt_b64")).unwrap();
        assert!(rebased.contains("text=\"Rebased\""), "agent 变更应落盘");
        assert!(rebased.contains("id=\"rb_extra\""), "无冲突放置应落盘");
        // 人类编辑保留：welcome_title 的 x=20（move 的结果，未被整体回灌冲掉）
        let title = rebased
            .lines()
            .find(|l| l.contains("id=\"welcome_title\""))
            .expect("welcome_title 在场");
        assert!(title.contains("x=20"), "人类 move 编辑必须保留：{title}");
    }

    /// L0 上下文整形端到端（真机引擎）：模板建板 + read_mbt 后，第二轮请求的
    /// 历史里必须含节点 id（id 可见性）且不含 check 围栏（~40-50% 冗余被剥）。
    #[tokio::test]
    async fn agent_loop_read_mbt_shaping_keeps_ids() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let (port, mock, bodies) = spawn_mock_llm(vec![
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "moonviz_op",
                     "arguments": "{\"op\": \"template login cs\"}"}},
                    {"id": "c2", "type": "function", "function": {"name": "read_mbt",
                     "arguments": "{}"}}
                ]}}]
            }),
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "已读取文档。"}}]
            }),
        ])
        .await;
        let out = run(
            &ENGINE,
            "建登录页并读取文档",
            None,
            "sk-test",
            "mock-model",
            &format!("http://127.0.0.1:{port}"),
            "auto",
            None,
        )
        .await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        let bs = bodies.lock().unwrap();
        assert!(bs.len() >= 2, "应有 2 轮请求");
        let second = &bs[1];
        assert!(
            second.contains("welcome_title"),
            "整形后的 read_mbt 结果必须保留节点 id（id 可见性是裁剪的硬边界）"
        );
        assert!(
            !second.contains("```mbt check"),
            "check 围栏块（节点声明的逐字重复）必须被剥除（note 文案里的 'mbt check' 字样不算围栏）"
        );
    }

    /// session 面宿主契约：经 ENGINE 宿主（node 驱动真 wasm）走完整 session
    /// 生命周期——open → lint/flows/list_artboards → close 全部可用。
    /// 这是只读路由的宿主层证据（agent.rs 路由 + 宿主包装 + wasm 导出三层）。
    #[tokio::test]
    async fn session_api_host_contract() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let seed = seed_doc("sd", 390, 844);
        // engine-v0.1.1-session 起只读 session 导出统一 {ok,data} 信封（上游 #4C）
        let lint = ENGINE.call("session_lint", &seed, "sd").await.unwrap();
        assert_eq!(lint["ok"], json!(true), "session_lint 应返回信封：{lint}");
        assert!(lint["data"].is_array(), "session_lint 的 data 应为违规数组：{lint}");
        let flows = ENGINE.call("session_flows", &seed, "").await.unwrap();
        assert_eq!(flows["ok"], json!(true), "session_flows 应返回信封：{flows}");
        assert!(flows["data"].is_array(), "session_flows 的 data 应为数组：{flows}");
        let arts = ENGINE.call("session_list_artboards", &seed, "").await.unwrap();
        let arr = arts["data"].as_array().expect("session_list_artboards 的 data 应为数组");
        assert!(arr.iter().any(|a| a.get("id").and_then(|v| v.as_str()) == Some("sd")));
        let bench = ENGINE.call("session_benchmark", &seed, "").await.unwrap();
        assert!(!bench["data"]["avg_score"].is_null(), "session_benchmark 应返回评分对象：{bench}");
        // 直调检视导出
        let tokens = ENGINE.call("list_tokens", "", "").await.unwrap();
        assert!(tokens.get("colors").is_some(), "list_tokens 应返回颜色分组：{tokens}");
        let themes = ENGINE.call("list_themes", "", "").await.unwrap();
        assert!(themes.as_array().is_some_and(|a| a.len() >= 5), "list_themes 应返回 6 主题");
    }

    /// 0.2 手势事件宿主契约：`event` 只读路由 → session_event（arg=artboard、
    /// in=事件 spec 两槽）；信封属 SESSION_MUTATING（运行时可改状态）——带 mbt
    /// 与宿主补的 artboards 索引；非法 spec 走引擎 unknown_event（不抛）。
    #[tokio::test]
    async fn session_event_host_contract() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let seed = seed_doc("sd", 390, 844);
        // 合法 spec：ok + mbt（canonical 前移信封）+ 宿主补的 artboards
        let ev = ENGINE.call("session_event", &seed, "sd swipe:left").await.unwrap();
        assert_eq!(ev["ok"], json!(true), "session_event 应返回 ok 信封：{ev}");
        assert!(ev["changes"].is_array(), "changes 应为数组：{ev}");
        assert!(ev["current"].as_str().is_some(), "应带运行时 current：{ev}");
        assert!(ev["mbt"].as_str().is_some_and(|m| !m.is_empty()), "SESSION_MUTATING 信封应带 canonical：{ev}");
        assert!(ev["artboards"].is_array(), "宿主应补画板索引：{ev}");
        // 非法 spec：引擎显式 unknown_event，宿主原样透传
        let bad = ENGINE.call("session_event", &seed, "sd nonsense:1").await.unwrap();
        assert_eq!(bad["ok"], json!(false), "{bad}");
        assert_eq!(bad["error"], json!("unknown_event"), "{bad}");
        // 参数不足：宿主侧显式报错（不得开会话）
        let few = ENGINE.call("session_event", &seed, "sd").await;
        assert!(few.is_err(), "缺 spec 应宿主报错：{few:?}");
    }

    /// engine-0.2.1 会话面宿主契约：collab / animation / protest / variants。
    /// 只读面走 {ok,data} 信封；variants fork/merge 是**改文档面**——成功信封必须
    /// 回传 canonical（宿主键前移，后续调用基于新文档）；protest 的断言 FAIL 不是
    /// 调用错误（ok:true + data.result.status=FAIL，双层语义）。
    #[tokio::test]
    async fn session_surface_021_host_contract() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let seed = seed_doc("sd", 390, 844);
        // 多 Agent 三方合并：纯只读（两 agent 改不同字段无冲突）
        let cm = ENGINE
            .call("session_collab_merge", &seed, "1 a=fill:btn:#000:#111 b=gap:btn:8:16")
            .await
            .unwrap();
        assert_eq!(cm["ok"], json!(true), "collab_merge 应成功：{cm}");
        assert_eq!(cm["data"]["sessions"], json!(2), "应报告两个 agent 会话：{cm}");
        // 动画：预设清单（无 _in 直调）+ 单节点 CSS（arg=node / arg2=preset）
        let ap = ENGINE.call("session_animation_presets", &seed, "").await.unwrap();
        assert_eq!(ap["ok"], json!(true), "{ap}");
        let presets = ap["data"]["presets"].as_array().expect("presets 数组");
        assert!(presets.len() >= 6, "预设应 ≥6：{ap}");
        let ac = ENGINE.call("session_animation_css", &seed, "btn fade_in").await.unwrap();
        assert_eq!(ac["ok"], json!(true), "{ac}");
        assert!(
            ac["data"]["css"].as_str().is_some_and(|c| c.contains("@keyframes")),
            "应生成 @keyframes CSS：{ac}"
        );
        let ac_bad = ENGINE.call("session_animation_css", &seed, "btn nope").await.unwrap();
        assert_eq!(ac_bad["ok"], json!(false), "{ac_bad}");
        assert!(
            ac_bad["error"].as_str().is_some_and(|e| e.contains("unknown_preset")),
            "{ac_bad}"
        );
        // 原型测试：PASS 与断言 FAIL 都保留 ok:true（verdict 在 data.result.status）
        let pt = ENGINE.call("session_protest", &seed, "sd render").await.unwrap();
        assert_eq!(pt["ok"], json!(true), "{pt}");
        assert_eq!(pt["data"]["result"]["status"], json!("PASS"), "{pt}");
        let pt_fail = ENGINE.call("session_protest", &seed, "sd tap:1:1>ghost").await.unwrap();
        assert_eq!(pt_fail["ok"], json!(true), "断言 FAIL 不是调用错误：{pt_fail}");
        assert_eq!(pt_fail["data"]["result"]["status"], json!("FAIL"), "{pt_fail}");
        // 变体：score 只读；fork 改文档并回传 canonical（宿主键前移）
        let vs = ENGINE.call("session_variants", &seed, "score").await.unwrap();
        assert_eq!(vs["ok"], json!(true), "{vs}");
        assert!(vs["data"]["scores"].is_array(), "{vs}");
        let vf = ENGINE.call("session_variants", &seed, "fork sd pv1,pv2").await.unwrap();
        assert_eq!(vf["ok"], json!(true), "{vf}");
        let canon = vf["mbt"].as_str().expect("fork 必须回传 canonical").to_string();
        // 用新 canonical 继续查询：fork 的板必须已入库
        let la = ENGINE.call("session_list_artboards", &canon, "").await.unwrap();
        let ids: Vec<String> = la["data"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        assert!(
            ids.iter().any(|n| n == "pv1") && ids.iter().any(|n| n == "pv2"),
            "fork 后应见新板：{la}"
        );
        let vm = ENGINE.call("session_variants", &canon, "merge pv1 sd").await.unwrap();
        assert_eq!(vm["ok"], json!(true), "{vm}");
        assert!(
            vm["mbt"].as_str().is_some_and(|m| !m.is_empty()),
            "merge 必须回传 canonical：{vm}"
        );
        // 本测试在共享实例上留了缓存会话（fork/merge 改文档）——与泄漏契约测试
        // 同策略：复位实例，避免 session_count_zero_after_close 的前置断言偶发竞争
        crate::wasmtime_host::hard_reset();
    }

    /// 空项目首 op 是 generate 时必须能落地（genUI 第一公民的**前提**）。
    /// 真实事故：种子引导只认 template/create，generate 作为首 op 时会话开不起来、
    /// 被当失败重试，模型只好退回逐个 place——420 步摆一屏、叠出重叠。
    /// 这条测试锁死"generate 可作为首个变更 op"。
    #[tokio::test]
    async fn generate_works_as_first_op_on_empty_project() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let mut state = EngineState::new(&ENGINE, None).expect("空状态可建");
        let r = state
            .moonviz_op(&format!("generate 登录页 as home spec={TEST_SPEC}"))
            .await;
        assert_eq!(r["ok"], json!(true), "generate 应能作为空项目的首个 op：{r}");
        assert!(
            state.mbt.as_deref().is_some_and(|m| m.contains("home")),
            "生成结果应写进自持 canonical"
        );
        // 种子板必须被清掉，只留生成的页
        let canon = state.mbt.clone().unwrap_or_default();
        assert!(
            !canon.contains(&format!("moonviz:artboard {SEED_BOARD}")),
            "种子画板应已在引导后删除"
        );
        assert_eq!(state.ops.len(), 1, "只记一条 op");
    }

    /// 首 op 的 generate 必须把**报告字段**一并交回（score/missing/autofix/template/artboard）。
    /// 提示词第 2 步要求模型读信封再 autofill 补缺；首屏生成恰恰最容易用 generate，
    /// 若信封只剩 {ok,op,revision,artboards}，模型拿不到缺什么、自愈了什么都看不见。
    #[tokio::test]
    async fn first_op_generate_keeps_report_fields() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let mut state = EngineState::new(&ENGINE, None).expect("空状态可建");
        let r = state
            .moonviz_op(&format!("generate 登录页 as home spec={TEST_SPEC}"))
            .await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["artboard"], json!("home"), "报告里的 artboard 字段应保留：{r}");
        assert_eq!(r["template"], json!("login"), "报告里的 template 字段应保留：{r}");
        assert!(r["score"]["total"].as_i64().is_some_and(|v| v > 0), "报告里应有质量评分：{r}");
        assert!(r["missing"]["page_type"].as_str().is_some(), "报告里应有缺失分析：{r}");
        assert!(r.get("autofix").is_some(), "报告里应有自愈统计：{r}");
        assert!(r.get("mbt").is_none(), "mbt 本体应剥除（与常规 generate 路由一致）");
    }

    /// #24 契约：generate 无 spec 必须显式失败并带可编辑草案（不再静默用引擎
    /// 内置规范）；带 spec 后成功，且生成结果真的采用 spec 主色——规范驱动的
    /// 判据是「换 spec 颜色就变」，而不是信封字段存在。
    #[tokio::test]
    async fn generate_requires_design_spec_and_applies_it() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let mut state = EngineState::new(&ENGINE, None).expect("空状态可建");
        let no_spec = state.moonviz_op("generate 登录页 as home").await;
        assert_eq!(no_spec["ok"], json!(false), "无 spec 应显式失败：{no_spec}");
        assert_eq!(no_spec["error"], json!("design_spec_required"), "{no_spec}");
        assert!(
            no_spec["design_spec_draft"]["palette"]["primary"].as_str().is_some(),
            "应随信封回传可编辑草案：{no_spec}"
        );
        assert!(state.mbt.is_none(), "spec 缺失不得提交任何画布变更");
        let ok = state
            .moonviz_op(&format!("generate 登录页 as home spec={TEST_SPEC}"))
            .await;
        assert_eq!(ok["ok"], json!(true), "{ok}");
        let canon = state.mbt.clone().unwrap_or_default();
        assert!(
            canon.to_lowercase().contains("#123456"),
            "生成应采用 spec 主色 #123456：{canon}"
        );
    }

    /// #29/#30/#31 修复回收锚定（引擎 e4977c2，2026-11-10）：
    /// place k=v 落内置节点（含 motion）、query 输出 motion、update motion 写面、
    /// validate 信封带 artboards（宿主辨「ok 但板空」）。上游回归时此测变红，
    /// 驱动提示词缓解重新登记（AGENTS.md issue 台账）。
    #[tokio::test]
    async fn place_kv_motion_roundtrip_after_upstream_fix() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let mut state = EngineState::new(&ENGINE, None).expect("空状态可建");
        let g = state
            .moonviz_op(&format!("generate 登录页 as home spec={TEST_SPEC}"))
            .await;
        assert_eq!(g["ok"], json!(true), "{g}");
        let p = state
            .moonviz_op("place home button m1 - 20 720 120 44 text=开始 motion=fade_in")
            .await;
        assert_eq!(p["ok"], json!(true), "place k=v 应对内置组件生效（#29）：{p}");
        let q = state.moonviz_op("query home").await;
        let inner = q.get("result").unwrap_or(&q);
        let nodes = inner
            .get("data")
            .or_else(|| inner.get("nodes"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let m1 = nodes
            .iter()
            .find(|n| n.get("id").and_then(|x| x.as_str()) == Some("m1"))
            .cloned()
            .unwrap_or(json!({}));
        assert_eq!(m1["text"], json!("开始"), "text 应落节点（#29）：{m1}");
        assert_eq!(m1["style"]["motion"], json!("fade_in"), "query 应输出 motion（#30）：{m1}");
        let u = state.moonviz_op("update home m1 motion=fade_in").await;
        assert_eq!(u["ok"], json!(true), "update motion= 写面（#30）：{u}");
        let bad = state.moonviz_op("place home button m2 - 160 720 120 44 notakey=1").await;
        assert_eq!(bad["ok"], json!(false), "未知键应显式拒绝：{bad}");
        // validate 信封带 artboards[{id,nodes}]（#31 宿主可见性）
        let mbt = state.mbt.clone().unwrap_or_default();
        let v = ENGINE.call("validate_mbt", &mbt, "").await.unwrap();
        assert!(
            v["artboards"].is_array() && v["artboards"][0]["nodes"].as_i64().is_some_and(|n| n > 0),
            "validate 信封应带 artboards 节点计数（#31）：{v}"
        );
    }

    /// 前置缓存方案三层锚定（2026-11-12「记忆低」反馈）：
    /// ① 项目地图含全部板/节点 id 且**字节稳定**（同文档同字节 ⇒ run 内 system
    ///    前缀缓存命中）；② read_mbt 无参=大纲、带板=单板源码段；
    ///    ③ 状态卡格式确定性（rev/板节点数/flows）。
    #[tokio::test]
    async fn project_map_is_dense_and_byte_stable() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let mut state = EngineState::new(&ENGINE, None).expect("空状态可建");
        let g = state
            .moonviz_op(&format!("generate 登录页 as home spec={TEST_SPEC}"))
            .await;
        assert_eq!(g["ok"], json!(true), "{g}");
        let _ = state.moonviz_op("flow home home login_btn back").await; // 结构类 op 刷 flows
        let m1 = state.compose_project_map().await;
        let m2 = state.compose_project_map().await;
        assert_eq!(m1, m2, "同文档 ⇒ 地图字节必须稳定（前缀缓存的前提）");
        assert!(m1.contains("home"), "地图应含画板 id：{m1}");
        assert!(m1.contains("ids:"), "地图应含节点 id 列表：{m1}");
        assert!(m1.contains("login_btn"), "登录模板的 login_btn 应可见：{m1}");
        assert!(m1.starts_with("PROJECT MAP"), "{m1}");
        // 大纲 = 同源合成；单板读取 = 只含该板视觉函数
        let ol = state.read_mbt_outline().await;
        assert_eq!(ol["ok"], json!(true));
        assert!(ol["outline"].as_str().is_some_and(|o| o.contains("home")), "{ol}");
        let canon = state.mbt.clone().unwrap_or_default();
        let sec = artboard_section(&canon, "home").expect("应能切出 home 段");
        assert!(sec.contains("visual_home"), "{sec}");
        assert_eq!(
            sec.matches("moonviz:artboard ").count(),
            1,
            "单板段只应携带自己的画板标记：{sec}"
        );
        // 状态卡格式
        let line = compose_state_line(&json!([{"id":"home","nodes":10},{"id":"set","nodes":8}]), 3, Some(1));
        assert_eq!(line, "rev=3 boards=[home:10,set:8] flows=1");
    }

    /// supersede 必须把大纲结果与全文 read_mbt 同类对待（最新一份保留、旧的占位化
    /// ——否则旧大纲与 read_mbt 各占一类，双份 stale 地图常驻上下文）。
    #[test]
    fn supersede_treats_outline_as_read_mbt() {
        let mk_tool = |id: &str, body: Value| {
            json!({"role": "tool", "tool_call_id": id, "content": serde_json::to_string(&body).unwrap()})
        };
        let mk_call = |id: &str| json!({"role":"assistant","tool_calls":[{"id":id,"type":"function","function":{"name":"read_mbt","arguments":"{}"}}]});
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            mk_call("c1"),
            mk_tool("c1", json!({"ok": true, "outline": "OLD OUTLINE"})),
            mk_call("c2"),
            mk_tool("c2", json!({"ok": true, "outline": "NEW OUTLINE"})),
        ];
        let shaped = supersede_stale_tool_results(&messages);
        let old = shaped[2]["content"].as_str().unwrap();
        assert!(old.contains("superseded") || old.len() < 60, "旧大纲应被占位化：{old}");
        assert!(shaped[4]["content"].as_str().is_some_and(|c| c.contains("NEW OUTLINE")), "最新大纲原样保留：{}", shaped[4]["content"]);
    }

    /// 生成式 UI 宿主契约：`generate` 是建画布的首选通道（一次调用产出整页，
    /// 布局由引擎确定性求解 + norms 自愈）。这条路由必须真的通——否则 agent 只能退回
    /// 逐 place，而逐 place 会让模型自己算坐标、叠出重叠（真实事故）。
    /// 同时锚定：意图里的空格不被按 token 切碎（"首页 列表" 是一个意图），
    /// 以及 `as <name>` 能指定画板 id。
    #[tokio::test]
    async fn session_generate_host_contract() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 引擎要求文档至少一个视觉块——空串开会话会 session_open_failed:-1
        let seed = seed_doc("sd", 390, 844);
        // 空格意图 + 显式命名（#24：generate 必须带 spec——三段式 op 直喂宿主）
        let r = ENGINE
            .call(
                "session_generate",
                &seed,
                &format!("登录页\u{1f}gen_login\u{1f}{TEST_SPEC}"),
            )
            .await
            .unwrap();
        assert_eq!(r["ok"], json!(true), "generate 应成功：{r}");
        assert_eq!(r["artboard"], json!("gen_login"), "as <name> 应指定画板 id：{r}");
        assert!(r["mbt"].as_str().is_some_and(|m| m.contains("gen_login")), "信封应回传 canonical");
        assert!(r["score"]["total"].as_i64().is_some_and(|v| v > 0), "应带质量评分：{r}");
        // 组合意图：多页 + 自动导航（同样要有种子文档才能开会话）
        let multi = ENGINE
            .call(
                "session_generate",
                &seed,
                &format!("登录+注册\u{1f}\u{1f}{TEST_SPEC}"),
            )
            .await
            .unwrap();
        assert_eq!(multi["ok"], json!(true), "组合意图应成功：{multi}");
        let canon = multi["mbt"].as_str().unwrap_or("");
        assert!(canon.matches("<!-- moonviz:artboard").count() >= 2, "组合意图应产出多块画板");
        // autofill 是 op（不是 session 导出），走 apply 通道
        let filled = ENGINE.call("session_apply_agent", canon, "autofill gen_login").await;
        if let Ok(v) = filled {
            // 生成式产物的缺失项可能为空（模板已自足），此时 autofill 也应幂等成功或明确拒绝
            assert!(v.get("ok").is_some(), "autofill 应返回信封：{v}");
        }
    }

    /// arg2 槽是 wasm 实例级状态，不会随会话清空。`generate` 的无名分支必须显式
    /// 清空它——否则残留的上一页 name 会让新页原地覆盖旧页（静默丢页），或把上一次
    /// constrain 的意图当画板名（造出垃圾画板）。这条测试锁死"无名 generate 不继承 name"。
    #[tokio::test]
    async fn generate_without_name_does_not_inherit_stale_arg2() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        let seed = seed_doc("sd", 390, 844);
        // 先带名生成一页，把 name 写进 arg2 槽
        let named = ENGINE
            .call(
                "session_generate",
                &seed,
                &format!("登录页\u{1f}named_page\u{1f}{TEST_SPEC}"),
            )
            .await
            .unwrap();
        assert_eq!(named["artboard"], json!("named_page"), "首次应使用显式名字：{named}");
        let after_named = named["mbt"].as_str().unwrap_or("").to_string();
        // 再无名生成：不得写到 named_page 上（那就是静默覆盖），应新增一页
        let anon = ENGINE
            .call(
                "session_generate",
                &after_named,
                &format!("首页 列表\u{1f}\u{1f}{TEST_SPEC}"),
            )
            .await
            .unwrap();
        assert_eq!(anon["ok"], json!(true), "无名 generate 应成功：{anon}");
        let got = anon["artboard"].as_str().unwrap_or("");
        assert_ne!(got, "named_page", "无名 generate 继承了残留 name（会把新页覆盖到旧页上）");
        let canon = anon["mbt"].as_str().unwrap_or("");
        let boards = canon.matches("<!-- moonviz:artboard ").count();
        assert!(boards >= 3, "应新增画板而不是覆盖（当前 {boards} 块：sd + named_page + 新页）");
    }

    /// 中途 LLM 失败（第二轮连接被拒）：已提交工作必须保留。
    #[tokio::test]
    async fn mid_run_llm_failure_preserves_committed_work() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // mock 第 1 轮返回 bootstrap tool_call；第 2 轮毒丸（null = 接受后直接断连）
        // → 模拟 LLM 中途失联。兜底响应不能用于此测试——它会把失败路径洗成正常收尾。
        let (port, mock, _bodies) = spawn_mock_llm(vec![serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "moonviz_op",
                 "arguments": "{\"op\": \"template login lg\"}"}}
            ]}}]
        }), serde_json::Value::Null]).await;
        let out = run(&ENGINE, "建一个登录页", None, "sk-test", "mock-model", &format!("http://127.0.0.1:{port}"), "auto", None).await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "部分成功应 ok:true: {out}");
        assert!(out["partial_error"].is_string(), "应带 partial_error: {out}");
        assert_eq!(out["stopReason"], json!("error"));
        assert_eq!(out["ops"], json!(["template login lg"]));
        let mbt = b64_decode(out["mbt_b64"].as_str().unwrap()).unwrap();
        assert!(mbt.contains("lg"), "已提交的 canonical mbt 不得丢失");
        assert!(out["render"]["artboards"].is_array(), "错误路径也要有 render 兜底");
    }

    /// 只读会话（仅 read_mbt）：终态 render 不得为 null（render_mbt 兜底）。
    #[tokio::test]
    async fn readonly_session_gets_render_fallback() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 输入用静态种子文档（合法 canonical，无需引擎生成）
        let mbt = seed_doc("rt", 390, 844);

        let (port, mock, _bodies) = spawn_mock_llm(vec![
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read_mbt", "arguments": "{}"}}
                ]}}]
            }),
            serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "当前文档包含画板 rt。"}}]
            }),
        ]).await;
        let out = run(&ENGINE, "看下现在的文档", Some(&b64_encode(&mbt)), "sk-test", "mock-model", &format!("http://127.0.0.1:{port}"), "auto", None).await;
        mock.abort();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["stopReason"], json!("done"));
        assert!(out["render"].is_object(), "只读会话 render 必须兜底非 null: {out}");
        assert!(out["render"]["artboards"].is_array(), "兜底 render 应含 artboards");
        assert!(out["mbt_b64"].is_string(), "mbt 应原样回传");
    }

    /// session 泄漏契约（上游 issues #1 补了 session_count 导出后可测）：
    /// 同一宿主进程内 open×2 → count=+2 → close×2 → count 归零。
    /// 引擎没有该导出时此项不可测（变异保持绿），现在锁定防回归。
    #[tokio::test]
    async fn session_count_zero_after_close() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 常驻实例：前序测试可能留下缓存会话——重置后「初始计数 0」断言才成立
        crate::wasmtime_host::hard_reset();
        let r = ENGINE.call("session_count_probe", &seed_doc(SEED_BOARD, 390, 844), "").await.unwrap();
        assert_eq!(r["before"], json!(0), "独立宿主进程初始计数应为 0：{r}");
        assert_eq!(r["during"], json!(2), "两次 open 后计数应为 2：{r}");
        assert_eq!(r["after"], json!(0), "close 后计数未归零——会话泄漏回归：{r}");
    }

    /// session_tap 只读链（_in 面唯一 f64 直参计划）：双画板 + flow + **非对称
    /// 坐标**断言导航。锁四件事——artboard 是第 1 参、坐标第 2/3 参（8d206b5 曾
    /// 把 artboard 当 x 解析致 tap 全灭）、x/y 不互换（非对称点 (120,30) 命中而
    /// 转置 (30,120) miss，转置 mutation 必红）、tap_in 直参序 [handle,F64,F64]。
    #[tokio::test]
    async fn session_tap_readonly_via_in_face() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 建目标画板 + 源画板按钮 + 流：tap (120,30)（按钮 [10,130]×[10,54] 内、
        // 转置点 (30,120) 在外）应导航到 __target
        let mut mbt = seed_doc(SEED_BOARD, 390, 844);
        for op in [
            "create __target 390 844",
            "place __seed button tp_b - 10 10",
            "flow __seed __target tp_b",
        ] {
            let r = ENGINE.call("session_apply_agent", &mbt, op).await.unwrap();
            assert_eq!(r["ok"], json!(true), "准备 op «{op}» 失败：{r}");
            mbt = r["mbt"].as_str().unwrap().to_string();
        }
        // 坐标/参数序回归（artboard 当 x、x/y 转置）都会让导航失败 → 这里红
        let r = ENGINE.call("session_tap", &mbt, "__seed 120 30").await.unwrap();
        assert_eq!(r["ok"], json!(true), "tap 应语义性成功：{r}");
        assert!(
            r["changes"].as_array().is_some_and(|c| !c.is_empty()),
            "命中交互流应有变更记录：{r}"
        );
        assert_eq!(r["current"], json!("__target"), "tap 应导航到目标画板：{r}");
        // 参数个数不足的诚实报错（宿主层 Err,不是 ok:false 信封）
        let bad = ENGINE.call("session_tap", &mbt, "__seed").await;
        assert!(bad.is_err(), "缺坐标参数应报错：{bad:?}");
        assert!(bad.unwrap_err().contains("op_missing_args"));
    }

    /// 会话缓存契约（agent 变更路径迁到 session_apply_agent 的核心机制）：
    /// 常驻 wasmtime 实例下，链式变更 op 的第二 op 必须命中缓存（宿主 hits/misses
    /// 计数断言 hits=1/misses=1；若退回逐次 open→close 会 misses=2、hits=0 → 红）。
    /// 静息 session_count 无法区分命中与失配重开（缓存槽两种情况都持有 1 个会话），
    /// 故宿主提供 session_cache_stats。
    #[tokio::test]
    async fn agent_session_cache_reuse() {
        engine_ready().await;
        let _engine_gate = engine_test_gate();
        // 常驻实例：hits/misses 是绝对值断言，重置后从零计数
        crate::wasmtime_host::hard_reset();

        let seed = seed_doc(SEED_BOARD, 390, 844);
        let r1 = ENGINE
            .call("session_apply_agent", &seed, "place __seed button cb_b - 10 10")
            .await
            .unwrap();
        assert_eq!(r1["ok"], json!(true), "首个变更应成功：{r1}");
        assert!(r1["artboards"].is_array(), "宿主应补画板索引：{r1}");
        let mbt1 = r1["mbt"].as_str().unwrap().to_string();

        // 链式第二 op 之前：缓存的会话应存活（静息计数 1，而非 0）
        let c1 = ENGINE.call("session_count_probe", &mbt1, "").await.unwrap();
        assert_eq!(c1["before"], json!(1), "变更后缓存会话应存活（静息计数 1）：{c1}");

        let r2 = ENGINE
            .call("session_apply_agent", &mbt1, "update __seed cb_b text=\"hi\"")
            .await
            .unwrap();
        assert_eq!(r2["ok"], json!(true), "链式第二 op 应命中缓存成功：{r2}");
        assert!(r2["mbt"].as_str().unwrap_or("").contains("hi"), "canonical 应含更新：{r2}");

        // 命中统计：r1 失配开库 1 次，r2 必须命中（hits=1/misses=1）。
        // 静息 session_count 无法区分「命中复用」与「失配重开」，故用宿主计数。
        let st = ENGINE.call("session_cache_stats", "", "").await.unwrap();
        assert_eq!(st["hits"], json!(1), "链式第二 op 必须命中缓存：{st}");
        assert_eq!(st["misses"], json!(1), "只有首次开库应失配：{st}");

        let c2 = ENGINE
            .call("session_count_probe", r2["mbt"].as_str().unwrap_or(""), "")
            .await
            .unwrap();
        assert_eq!(c2["before"], json!(1), "缓存键前移后仍应恰好持有一个会话：{c2}");
    }
}
