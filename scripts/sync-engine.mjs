#!/usr/bin/env node
// 引擎同步（预编译 wasm 产物）：把 MoonViz 引擎的**标准** wasm 产物拉到 frontend/vendor/。
//
// 引擎以 GitHub Releases 的 classic wasm（`moonviz-wasm-classic-<version>.wasm`，docs 的
// #wasm 节的「标准 wasm 产物」——纯 WASM MVP、宿主中立、零 import）分发；wasm-gc 变体
// （npm moonviz-engine-wasm）依赖 JS String Builtins 提案、仅 V8 类引擎可跑，本仓库不用。
// classic 的字符串是 linear memory 对象（[refcnt][len][UTF-16LE]），宿主侧做编解码
// （见 engine-host.mjs 的 makeStrCodec）；入参方向暂无引擎堆分配辅助，宿主在初始内存
// 之上写字符串对象（高水位上移防碰撞）。
//
// 产物：
//   frontend/vendor/moonviz.wasm          引擎本体（gitignore，构建/开发期拉取）
//   frontend/vendor/components.json       组件清单快照（同步时用真机探针验证生成，入库）
//   frontend/vendor/engine-manifest.json  版本与校验信息（gitignore，诊断用）
//
// 同步时会用 Node 实例化真机 wasm 做「发布前契约检查」：
//   1. 必需导出（apply_human_op / apply_agent_op / render_mbt / validate_mbt /
//      list_templates / export_html / version_info）全部在场；
//   2. 模板 id 集合与 src-tauri/src/agent.rs 的 ENGINE_TEMPLATES 一致；
//   3. 组件快照逐个 place 探针——引擎不认的 id 一律不写入快照。
// 本机无法实例化 wasm 时降级为警告只落文件；实例化成功后探针失败则硬退出（引擎回归）。
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir } from 'node:os';

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const dst = join(root, 'frontend', 'vendor');

// —— 引擎版本锚点（升级 = 改这里 + 重跑本脚本 + cd src-tauri && cargo test）——
const ENGINE_VERSION = '0.2.0';
const RELEASE_TAG = `engine-v${ENGINE_VERSION}`;
// 资产名里的 wasm 版本（0.1.2 起与 release tag 同步；此前 tag 带后缀、资产沿用短版号）
const WASM_ARTIFACT_VERSION = '0.2.0';
// 资产文件名（标准 classic wasm；变体叫 moonviz-wasm-gc-*，本仓库不用）
const WASM_ASSET = `moonviz-wasm-classic-${WASM_ARTIFACT_VERSION}.wasm`;
// 标准 wasm SDK：GitHub Releases 的 WasmGC 直链 .wasm（非 tarball）
const WASM_URL =
  process.env.MOONVIZ_WASM_URL ||
  `https://github.com/asdshuaishuai/moonviz/releases/download/${RELEASE_TAG}/${WASM_ASSET}`;
// 下载的 .wasm 文件整体 sha512（npm 无此产物；校验值取自 release 资产）
// engine-v0.2.0（2026-11-17 发布；sha256 8a690587… 是同一份字节的 hex 视图）
const WASM_SHA512 =
  'sha512-ncZfxJdlpdr4PQOXvoq+zRUksIdsxnLrQN9H/BqqG5Q6mCGXASWPfmDN7IEfe3XtWPq3wBVpjwCjScpsbRvvzg==';

const REQUIRED_EXPORTS = [
  'apply_human_op', 'apply_agent_op', 'render_mbt', 'validate_mbt',
  'list_templates', 'export_html', 'version_info',
];
// 非 session 的检视导出（session API 之外的直调面）
const INSPECTION_EXPORTS = ['list_components', 'list_ops', 'list_tokens', 'list_themes'];
// `_in` 字节契约面（engine-v0.1.2，issue #8）：三槽 reset/push 辅助 + 全部带
// 文本入参导出的 `*_in` 变体。wasmtime_host 与前端 engSlotLoad 的写路径。
const IN_FACE_EXPORTS = [
  'in_reset', 'in_push', 'arg_reset', 'arg_push', 'arg2_reset', 'arg2_push',
  'render_mbt_in', 'validate_mbt_in', 'export_html_in',
  'apply_agent_op_in', 'apply_human_op_in',
  'session_open_in', 'session_apply_agent_in', 'session_apply_human_in',
  'session_auto_fix_in', 'session_component_compile_b64_in', 'session_constrain_in',
  'session_critique_in', 'session_export_svg_in', 'session_extract_design_system_in',
  'session_generate_responsive_in', 'session_infer_missing_in', 'session_infer_page_type_in',
  'session_interactions_in', 'session_lint_in', 'session_open_project_json_in',
  'session_query_nodes_in', 'session_spec_in', 'session_states_in', 'session_tap_in',
  'session_history_in', 'session_generate_in', 'session_event_in',
  'session_collab_merge_in', 'session_animation_css_in', 'session_protest_in',
  'session_variants_in',
];

// session API（31 个，0.2 新增 session_event 手势面）：有状态句柄，覆盖 CLI/MCP 的会话型能力（lint/critique/
// 导出 SVG/交互运行时等）。agent.rs 的只读 op 路由依赖这组导出。
// session_count（泄漏可测）与 session_open_project_json（save→open 回灌）
// 是 engine-v0.1.1-session 新增（上游 issues #1/#4B）。
// session_generate（生成式 UI：确定性意图→模板→自愈→评分）是引擎 dev 线新增，
// 宿主经 op 串 `generate <intent>` 或直调导出两条路径都可达。
// session_snapshot / session_generate_spec（引擎 dev 线 #24/#28）：原子快照
// （revision/seq/canonical/render/delta/animations）与规范驱动生成——均无文本
// 入参，不在 `_in` 槽面内。
const SESSION_EXPORTS = [
  'session_open', 'session_close', 'session_apply_agent', 'session_apply_human',
  'session_export_svg', 'session_lint', 'session_critique', 'session_auto_fix',
  'session_query_nodes', 'session_list_artboards', 'session_flows', 'session_interactions',
  'session_states', 'session_spec', 'session_constrain', 'session_infer_page_type',
  'session_infer_missing', 'session_extract_design_system', 'session_generate_responsive',
  'session_benchmark', 'session_save', 'session_component_compile_b64',
  'session_library_snapshot', 'session_tap', 'session_count', 'session_open_project_json',
  'session_history', 'session_generate', 'session_snapshot', 'session_generate_spec',
  'session_event',
  // 0.2.1-dev 新会话面（P0-1 搁浅模块出井）：collab/animation/protest/variants。
  // variants 的 fork/merge 是**改文档面**（成功信封带 canonical mbt、seq 递增），
  // score / collab_merge / animation / protest 均为只读（{ok,data} 信封）。
  'session_collab_merge', 'session_animation_presets', 'session_animation_css',
  'session_protest', 'session_variants',
];

// 组件描述词典（本地展示文案，前端面板 tooltip 与 agent list_components 共用）。
// 组件的存在性/kind/category/variants/default_size 的**事实源是引擎
// list_components 导出**（52 组件注册表）；导出无 description 字段，文案留本地。
const COMPONENT_DESCRIPTIONS = {
  button: '操作按钮。支持 primary/secondary/danger。',
  text_input: '文本输入框。',
  card: '卡片容器。垂直布局。',
  app_bar: '顶部导航栏。',
  divider: '分隔线。',
  heading: '标题。h1=32px h2=24px h3=20px h4=16px。',
  body_text: '正文。body=14px caption=12px。',
  badge: '徽标。',
  rect: '通用矩形：面板/背景条/装饰块。',
  checkbox: '复选框。',
  switch: '开关。',
  radio: '单选圆点。',
  avatar: '头像占位。',
  search_bar: '搜索框（占位文字 text 设置）。',
  progress: '进度条。',
  chip: '筛选/标签 chip。',
  fab: '悬浮操作按钮。',
  list_item: '列表行（text 为标题）。',
  tab_bar: '标签栏容器。',
  image: '图片占位。',
  slider: '滑杆轨道。',
  alert: '警告条。info/success/error/warning。',
  toast: '轻提示。',
  snackbar: '底部通知条。',
  skeleton: '加载骨架。text/circle/block。',
  spinner: '加载指示器。',
  meter: '度量条（用量指示）。',
  dialog: '对话框。default/modal。',
  drawer: '抽屉。left/right。',
  popover: '气泡弹层。',
  tooltip: '深色提示气泡。',
  menu: '下拉菜单。',
  breadcrumb: '面包屑导航。',
  pagination: '分页器。',
  stepper: '步骤指示点。',
  navbar: 'Web 顶部导航条。',
  bottom_nav: '底部导航栏。',
  textarea: '多行文本输入。',
  select: '下拉选择框。',
  combobox: '可输入组合框。',
  datepicker: '日期选择框。',
  file_upload: '文件上传区。default/dashed。',
  rating: '评分。',
  tag: '标签。',
  stat: '数据统计块。',
  /* 0.1.3 新增（+13） */
  multi_select: '多选下拉框。',
  toggle_group: '分段切换组（互斥多选项）。',
  steps: '步骤条（横向进度指示）。',
  status_dot: '状态圆点。',
  scrim: '全屏遮罩层（弹层底衬）。',
  hover_card: '悬停预览卡。',
  lightbox: '灯箱大图查看器。',
  command_palette: '命令面板（⌘K 弹层）。',
  chat_bubble: '聊天气泡。',
  marquee: '跑马灯滚动条幅。',
  masonry: '瀑布流布局容器。',
  bento_grid: '便当格布局容器。',
  resize_handle: '缩放手柄。',
  kbd: '键盘按键样式。',
  table: '表格。default/striped。',
  accordion: '折叠面板。',
  carousel: '轮播容器。',
  timeline: '时间轴。',
  button_group: '按钮组。default/attached。',
  link: '链接文字。',
};

// 与前端/agent 共用的最小种子文档（引擎要求至少一个视觉块才能承载 op）。
const seedDoc = (id, w, h) => `---
moonviz:
  format: visual-document
  revision: 1
  entry: ${id}
---

# ${id}

<!-- moonviz:artboard ${id} -->
\`\`\`mbt
fn visual_${id}() -> @decl.Prototype {
  let page = @decl.prototype(name="${id}", width=${w}.0, height=${h}.0)
  page
}
\`\`\`
`;

function fail(msg) {
  console.error(`[sync-engine] ${msg}`);
  process.exit(1);
}

function sha512Base64(buf) {
  return 'sha512-' + createHash('sha512').update(buf).digest('base64');
}

/** 本地集成源解析（模式语义，2026-10-11 收紧）：
 * - --dev（beforeDevCommand / dev.sh / 手动 dev）：ENGINE_LOCAL 标记或
 *   MOONVIZ_WASM_PATH 生效——本地测试期 rebuild 持续使用本地构建
 * - --release（beforeBuildCommand，生产打包）：本地源**硬性忽略**——
 *   生产构建绝不走本地引擎；标记在场时醒目告警（CI 全新检出无标记，不受影响）
 * - --local <path>：dev 动作，写/更新标记并立即使用
 * 删除标记文件即恢复纯 Release 锚定。 */
function resolveLocalPath(markerPath, mode) {
  const env = process.env.MOONVIZ_WASM_PATH;
  if (env) return env;
  if (mode === 'release') return undefined;
  if (existsSync(markerPath)) {
    const p = readFileSync(markerPath, 'utf8').trim();
    if (p) return p;
  }
  return undefined;
}

async function download(local, mode) {
  if (local) {
    // 点名本地构建却不存在的文件必须 fast-fail，不得回落网络下载——
    // 回落会装上发布产物再被 sha 豁免放行，还打着「本地构建」标签
    // （契约探针只校验导出面/模板计数，挡不住内容差异）
    if (!existsSync(local)) {
      fail(`本地 wasm 不存在（${local}）——引擎 dev 构建了吗？或删除 ENGINE_LOCAL 标记恢复 Release 锚定`);
    }
    console.log(`[sync-engine] 本地集成：${local}`);
    return readFileSync(local);
  }
  // 哈希命中的本地文件直接复用（网络抖动/离线不打断构建）——锚定 sha512 同源校验
  if (existsSync(local) && sha512Base64(readFileSync(local)) === WASM_SHA512) {
    console.log('[sync-engine] 本地 wasm 哈希与锚定一致，跳过下载');
    return readFileSync(local);
  }
  console.log(`[sync-engine] 下载 ${WASM_URL}`);
  const res = await fetch(WASM_URL);
  if (!res.ok) fail(`下载失败：HTTP ${res.status}`);
  return Buffer.from(await res.arrayBuffer());
}

// classic wasm：零 import，标准实例化；字符串经内存编解码（三宿主同构）
function instantiate(bytes) {
  return new WebAssembly.Instance(new WebAssembly.Module(bytes), {}).exports;
}

/// 宿主侧字符串编解码：classic 的字符串对象布局为
/// [refcnt@ptr-8][长度@ptr-4][UTF-16LE 数据@ptr+0]。
/// 写入用负 refcnt（不朽，引擎 GC 不回收），地址取引擎初始内存之上的高水位区
/// （每次上移，防引擎 bump 堆长入后碰撞）。
function makeStrCodec(ex) {
  const INITIAL = ex.memory.buffer.byteLength;
  // 写入区安全不变量：引擎的 bump 堆顶**永远不超过当前内存大小**（超了它就会先 grow）。
  // 所以只要写入区位于「当前内存大小 + 余量」之上，就绝不会被引擎堆覆盖。
  // 引擎增长过内存（其堆顶上移）时，把写入区重新锚到当前内存之上。
  let writeOff = INITIAL + 65536;
  let lastSize = INITIAL;
  const readStr = (ptr) => {
    const mem = new DataView(ex.memory.buffer);
    const len = Math.min(mem.getUint32(ptr - 4, true) & 0x0FFFFFFF, (ex.memory.buffer.byteLength - ptr) / 2);
    let s = '';
    for (let i = 0; i < len; i++) s += String.fromCharCode(mem.getUint16(ptr + i * 2, true));
    return s;
  };
  const writeStr = (s) => {
    const cur = ex.memory.buffer.byteLength;
    if (cur !== lastSize) {
      // 引擎增长过内存 → 其堆已上移 → 写入区跳到当前内存之上（64KB 余量）
      writeOff = Math.max(writeOff, cur + 65536);
      lastSize = cur;
    }
    const need = 16 + s.length * 2;
    if (ex.memory.buffer.byteLength < writeOff + need) {
      ex.memory.grow(Math.ceil((writeOff + need + 65536 - ex.memory.buffer.byteLength) / 65536));
    }
    const mem = new DataView(ex.memory.buffer);
    mem.setUint32(writeOff - 8, 0xFFFFFFE0, true);   // refcnt 负值 = 不朽对象，引擎 GC 不回收
    mem.setUint32(writeOff - 4, s.length, true);     // header = 长度
    for (let i = 0; i < s.length; i++) mem.setUint16(writeOff + i * 2, s.charCodeAt(i), true);
    const ptr = writeOff;
    writeOff = ptr + need + 4096;
    return ptr;
  };
  return { readStr, writeStr };
}

function agentTemplateIds() {
  const src = readFileSync(join(root, 'src-tauri', 'src', 'agent.rs'), 'utf8');
  const m = src.match(/const ENGINE_TEMPLATES[^=]*=\s*(?:r#)?"([\s\S]*?)"(?:#)?;/);
  if (!m) fail('无法从 src-tauri/src/agent.rs 解析 ENGINE_TEMPLATES');
  return [...m[1].matchAll(/[a-z0-9_]+(?=\()/g)].map((x) => x[0]);
}

async function contractProbe(exports, wasmBytes) {
  const missing = REQUIRED_EXPORTS.filter((n) => typeof exports[n] !== 'function');
  if (missing.length) fail(`wasm 缺少必需导出：${missing.join(', ')}`);
  const missInsp = INSPECTION_EXPORTS.filter((n) => typeof exports[n] !== 'function');
  if (missInsp.length) fail(`wasm 缺少检视导出：${missInsp.join(', ')}`);
  // 0.2 测引入的 session 导出（session_event 手势面）：dev 模式必查（本地 wasm 必须
  // 全量），release 锚定（如 engine-v0.1.11）缺它只告警不拦构建——0.2 独有能力
  // 在该锚定下不可用是已知态，客户端按能力探测诚实降级（2026-11-17 本地安装实测）
  // 发布锚点落后于本地 dev 线时允许缺失的导出（release 档告警放行）。
  // 0.2 独有：session_event 手势面；0.2.1 独有：collab/animation/protest/variants
  // 会话面（engine-v0.2.0 锚点尚无——0.2.1 未发布前 CI 必须走这一档）。
  const session02Extras = [
    'session_event', 'session_event_in',
    'session_collab_merge', 'session_animation_presets', 'session_animation_css',
    'session_protest', 'session_variants',
    'session_collab_merge_in', 'session_animation_css_in', 'session_protest_in',
    'session_variants_in',
  ];
  const releaseMode = process.argv.includes('--release');
  const missSess = SESSION_EXPORTS.filter((n) => typeof exports[n] !== 'function');
  if (missSess.length) {
    if (releaseMode && missSess.every((n) => session02Extras.includes(n))) {
      console.warn(
        '[sync-engine] ⚠ Release 锚定缺 0.2 独有 session 导出：' +
          missSess.join(', ') +
          ' —— 相关能力（手势事件等）在本打包不可用，客户端能力探测会诚实降级',
      );
    } else {
      fail(`wasm 缺少 session API 导出：${missSess.join(', ')}`);
    }
  }
  const missIn = IN_FACE_EXPORTS.filter((n) => typeof exports[n] !== 'function');
  if (missIn.length) {
    if (releaseMode && missIn.every((n) => session02Extras.includes(n))) {
      console.warn('[sync-engine] ⚠ Release 锚定缺 0.2 独有 _in 导出：' + missIn.join(', '));
    } else {
      fail(`wasm 缺少 _in 契约面导出：${missIn.join(', ')}`);
    }
  }

  // classic wasm：字符串经内存编解码（读方向；写方向生产路径已迁 `_in` 槽——
// 本脚本的 writeStr 仅服务经典面探针与组件 place 验证）
  const { readStr, writeStr } = makeStrCodec(exports);

  // `_in` 字节契约面实跑（engine-v0.1.2 起，issue #8）：写路径是 wasmtime_host
  // 与前端 engSlotLoad 的生命线，坏契约在这里红而不是下游炸
  {
    const slotLoad = (reset, push, text) => {
      exports[reset]();
      const bytes = new TextEncoder().encode(text);
      for (let i = 0; i < bytes.length; i += 4) {
        const n = Math.min(4, bytes.length - i);
        let le = 0;
        for (let j = 0; j < n; j++) le |= bytes[i + j] << (8 * j);
        exports[push](le, n);
      }
    };
    // a) in 槽：validate_mbt_in
    slotLoad('in_reset', 'in_push', seedDoc('__seed', 390, 844));
    const rIn = JSON.parse(readStr(exports.validate_mbt_in()));
    if (rIn.ok !== true) fail(`_in 契约面实跑失败：validate_mbt_in → ${JSON.stringify(rIn).slice(0, 120)}`);
    // b) 空输入：空槽直接调 —— 自 #27 起空文档是**合法初始态**（validate ok、
    // 零视觉块），不再是错误；此处锚定新契约（反向断言：引擎不得把空态报成错）。
    exports.in_reset();
    const rEmpty = JSON.parse(readStr(exports.validate_mbt_in()));
    if (rEmpty.ok !== true) fail(`_in 空输入应为合法初始态（#27）：${JSON.stringify(rEmpty).slice(0, 120)}`);
    // c0) arg 槽 + apply 实跑(生产生命线):in=mbt, arg=op → apply_human_op_in
    slotLoad('in_reset', 'in_push', seedDoc('__seed', 390, 844));
    slotLoad('arg_reset', 'arg_push', 'place __seed button probe_b - 10 10');
    const rApply = JSON.parse(readStr(exports.apply_human_op_in()));
    if (rApply.ok !== true) fail(`_in 契约面实跑失败：apply_human_op_in → ${JSON.stringify(rApply).slice(0, 120)}`);
    // c) arg 槽 + tap 参数序：open_in → arg_push(artboard) → tap_in(h, x, y)
    slotLoad('in_reset', 'in_push', seedDoc('__seed', 390, 844));
    const hTap = exports.session_open_in();
    if (!Number.isInteger(hTap) || hTap < 0) fail(`session_open_in 失败：${hTap}`);
    slotLoad('arg_reset', 'arg_push', '__seed');
    const rTap = JSON.parse(readStr(exports.session_tap_in(hTap, 10.5, 20.5)));
    if (rTap.ok !== true) fail(`_in tap 实跑失败（参数序回归？）：${JSON.stringify(rTap).slice(0, 120)}`);
    exports.session_close(hTap);
  }

  // session 生命周期实跑（不只是存在性）：种子文档 open → lint → save 回灌 → close
  const probeDoc = seedDoc('__seed', 390, 844);
  const count0 = exports.session_count();
  if (typeof count0 !== 'number') fail(`session_count 应返回裸数字，得到 ${typeof count0}`);
  const handle = exports.session_open(writeStr(probeDoc));
  if (!Number.isInteger(handle) || handle < 0) fail(`session_open 失败：handle=${handle}`);
  if (exports.session_count() !== count0 + 1) fail('session_count 未随 open 递增（上游 #1 回归）');
  // lint 自 engine-v0.1.1-session 起经 {ok,data} 信封返回（data=违规数组）——可解析即通过
  try { JSON.parse(readStr(exports.session_lint(handle, writeStr('__seed')))); }
  catch { fail('session_lint 返回非 JSON'); }
  // 0.2.1 会话面实跑（collab/animation/protest/variants）：导出在场即严格断言，
  // 缺失（release 锚点 0.2.0）降级告警——本地 dev 线必须全量通过。
  if (typeof exports.session_variants === 'function') {
    const j = (s, what) => {
      try { return JSON.parse(s); } catch { fail(`${what} 返回非 JSON：${String(s).slice(0, 120)}`); }
    };
    const cm = j(readStr(exports.session_collab_merge(
      handle, writeStr('1 a=fill:btn:#000:#111 b=gap:btn:8:16'))), 'session_collab_merge');
    if (cm.ok !== true) fail(`session_collab_merge 应成功：${JSON.stringify(cm).slice(0, 140)}`);
    const cmBad = j(readStr(exports.session_collab_merge(handle, writeStr('garbage'))), 'session_collab_merge');
    if (!(cmBad.ok === false && String(cmBad.error).includes('collab_spec'))) {
      fail(`collab_merge 非法规格应拒绝：${JSON.stringify(cmBad).slice(0, 140)}`);
    }
    const ap = j(readStr(exports.session_animation_presets(handle)), 'session_animation_presets');
    if (!(ap.ok === true && ap.data && Array.isArray(ap.data.presets) && ap.data.presets.length >= 6)) {
      fail(`animation_presets 信封异常：${JSON.stringify(ap).slice(0, 140)}`);
    }
    const ac = j(readStr(exports.session_animation_css(
      handle, writeStr('btn'), writeStr('fade_in'))), 'session_animation_css');
    if (!(ac.ok === true && ac.data && typeof ac.data.css === 'string' && ac.data.css.includes('@keyframes'))) {
      fail(`animation_css 信封异常：${JSON.stringify(ac).slice(0, 140)}`);
    }
    const acBad = j(readStr(exports.session_animation_css(
      handle, writeStr('btn'), writeStr('nope'))), 'session_animation_css');
    if (!(acBad.ok === false && String(acBad.error).includes('unknown_preset'))) {
      fail(`animation_css 未知预设应拒绝：${JSON.stringify(acBad).slice(0, 140)}`);
    }
    const pt = j(readStr(exports.session_protest(
      handle, writeStr('__seed'), writeStr('render'))), 'session_protest');
    if (!(pt.ok === true && pt.data && String(JSON.stringify(pt.data)).includes('"status":"PASS"'))) {
      fail(`protest 应 PASS：${JSON.stringify(pt).slice(0, 160)}`);
    }
    // 双层语义：断言 FAIL 不是调用错误（仍是 ok:true 只读信封，data 里 status=FAIL）
    const ptFail = j(readStr(exports.session_protest(
      handle, writeStr('__seed'), writeStr('tap:1:1>ghost'))), 'session_protest');
    if (!(ptFail.ok === true && String(JSON.stringify(ptFail.data)).includes('"status":"FAIL"'))) {
      fail(`protest 断言 FAIL 必须保留 ok:true 信封：${JSON.stringify(ptFail).slice(0, 160)}`);
    }
    const vs = j(readStr(exports.session_variants(handle, writeStr('score'))), 'session_variants');
    if (!(vs.ok === true && vs.data && Array.isArray(vs.data.scores))) {
      fail(`variants score 信封异常：${JSON.stringify(vs).slice(0, 140)}`);
    }
    // fork/merge 是改文档面：成功信封必须回传 canonical mbt（宿主键前移的生命线）
    const vf = j(readStr(exports.session_variants(
      handle, writeStr('fork __seed probe_v1,probe_v2'))), 'session_variants');
    if (!(vf.ok === true && typeof vf.mbt === 'string' && vf.mbt)) {
      fail(`variants fork 必须回传 canonical mbt：${JSON.stringify(vf).slice(0, 160)}`);
    }
    const vm = j(readStr(exports.session_variants(
      handle, writeStr('merge probe_v1 __seed'))), 'session_variants');
    if (!(vm.ok === true && typeof vm.mbt === 'string' && vm.mbt)) {
      fail(`variants merge 必须回传 canonical mbt：${JSON.stringify(vm).slice(0, 160)}`);
    }
  } else {
    console.warn('[sync-engine] ⚠ 当前引擎缺 0.2.1 会话面（collab/animation/protest/variants）——跳过实跑断言（release 锚点落后，本地 dev 线必须通过）');
  }
  // save→open 回灌（上游 #4B）：session_save 的 data 必须经 session_open_project_json 还原
  const sv = JSON.parse(readStr(exports.session_save(handle)));
  if (sv.ok !== true || typeof sv.data !== 'string' || !sv.data) {
    fail(`session_save 信封异常：${JSON.stringify(sv).slice(0, 120)}`);
  }
  const hRe = exports.session_open_project_json(writeStr(sv.data));
  if (!Number.isInteger(hRe) || hRe < 0) fail(`session_open_project_json 回灌失败：handle=${hRe}`);
  if (exports.session_count() !== count0 + 2) fail('session_count 未计入回灌会话');
  if (!exports.session_close(hRe)) fail('回灌会话 close 失败');
  if (!exports.session_close(handle)) fail('session_close 失败');
  if (exports.session_count() !== count0) fail('session_close 后计数未归零（会话泄漏回归）');
  // list_ops 应给出 mutating op 注册表（op 面事实源）
  const ops = JSON.parse(readStr(exports.list_ops()));
  // SKILL/AGENTS 承诺 ≥25（引擎 v0.1.1-session 实际 25 op）——探针与文档口径一致
  if (!Array.isArray(ops) || ops.length < 25) fail(`list_ops 注册表收缩（期望 ≥25）：${JSON.stringify(ops).slice(0, 120)}`);

  const engineIds = JSON.parse(readStr(exports.list_templates()))
    .map((t) => t.id ?? t.template_id ?? t);
  const agentIds = agentTemplateIds();
  const drift =
    engineIds.filter((x) => !agentIds.includes(x))
    .concat(agentIds.filter((x) => !engineIds.includes(x)));
  if (drift.length) {
    fail(`模板清单与 agent.rs ENGINE_TEMPLATES 不一致（差异：${drift.join(', ')}）——两边必须一起改`);
  }

  // 组件清单：引擎 list_components 导出是**事实源**（完整注册表，本仓库不再
  // 手工维护候选清单），逐个 place 探针验证可放置（自动裁剪异常 id），
  // description 取本地 COMPONENT_DESCRIPTIONS（导出无此字段）。
  const listed = JSON.parse(readStr(exports.list_components()));
  if (!Array.isArray(listed) || !listed.length) fail(`list_components 异常：${JSON.stringify(listed).slice(0, 120)}`);
  const dummy = seedDoc('__seed', 390, 844);
  const gateDebt = [];
  const components = [];
  for (const c of listed) {
    if (!c || typeof c.id !== 'string' || !Array.isArray(c.variants)) {
      fail(`list_components 条目形状异常：${JSON.stringify(c).slice(0, 80)}`);
    }
    const r = JSON.parse(readStr(exports.apply_human_op(
      writeStr(dummy),
      writeStr(`place __seed ${c.id} probe_${c.id} - 10 10`),
    )));
    if (r.ok) {
      // 双门观察（issues #12）：人类门可 place ≠ AgentGate 必放行——但统一探针位置
      // (10,10) 无法代表每个组件的合法几何（fill 宽组件如 app_bar 在偏移处必触发
      // contained_in_parent，是探针 artifact 而非组件债），因此只计数警告不 fail。
      // 真实债务出现时应进 agent.rs 的 AGENT_GATE_DEBT 登记而非这里。
      const ag = JSON.parse(readStr(exports.apply_agent_op(
        writeStr(dummy),
        writeStr(`place __seed ${c.id} probe_${c.id} - 10 10`),
      )));
      if (!ag.ok) {
        gateDebt.push(c.id);
      }
      if (!COMPONENT_DESCRIPTIONS[c.id]) {
        console.warn(`[sync-engine] 组件 ${c.id} 无本地描述文案（tooltip 将为空）——补 COMPONENT_DESCRIPTIONS`);
      }
      components.push({
        id: c.id, kind: c.kind, category: c.category,
        variants: c.variants, default_size: c.default_size,
        description: COMPONENT_DESCRIPTIONS[c.id] || '',
        // 引擎 1.0 起随条目下发组件规范（尺寸/圆角），透传入快照——
        // agent list_components 工具输出因此携带规范，弱模型选组件即见
        ...(c.norm ? { norm: c.norm } : {}),
      });
    } else {
      console.warn(`[sync-engine] 组件 ${c.id} place 探针失败（跳过）：${r.error}`);
    }
  }
  // 0.2.1 op 语法面实跑（apply 门）：paint-list 渐变 / 矢量 path / theme 新预设。
  // 版本门控：release 锚点 0.2.0 无 path（矢量 v1 是 0.2.1-dev 新增）→ 告警放行；
  // 本地 dev 线（0.2.1+）必须全量通过。
  const ver = (() => { try { return JSON.parse(readStr(exports.version_info())).version || ''; } catch { return ''; } })();
  if (/^(0\.2\.1|0\.3|1\.)/.test(ver)) {
    let d = seedDoc('__seed', 390, 844);
    const step = (op) => {
      const r = JSON.parse(readStr(exports.apply_human_op(writeStr(d), writeStr(op))));
      if (r.ok === true && typeof r.mbt === 'string') d = r.mbt;
      return r;
    };
    const pr = step('place __seed rect probe_v - 10 10');
    if (!pr.ok) fail(`0.2.1 place rect 失败：${JSON.stringify(pr).slice(0, 120)}`);
    const fg = step('update __seed probe_v fill=linear:#FF5722:#7C3AED@135');
    if (!fg.ok) fail(`paint-list 渐变应接受：${JSON.stringify(fg).slice(0, 140)}`);
    const fb = step('update __seed probe_v fill=bogus:nope');
    if (!(fb.ok === false && String(fb.error).includes('paint_invalid'))) {
      fail(`非法 paint 应拒绝：${JSON.stringify(fb).slice(0, 140)}`);
    }
    const pv = step('update __seed probe_v path="M0 0 L40 0 L40 40 Z"');
    if (!pv.ok) fail(`矢量 path 应接受：${JSON.stringify(pv).slice(0, 140)}`);
    const pb = step('update __seed probe_v path="M0 0 L"');
    if (!(pb.ok === false && String(pb.error).includes('path_invalid'))) {
      fail(`非法 path 应拒绝：${JSON.stringify(pb).slice(0, 140)}`);
    }
    const th = step('theme apple');
    if (!th.ok) fail(`theme apple 应接受：${JSON.stringify(th).slice(0, 140)}`);
  } else {
    console.warn(`[sync-engine] ⚠ 引擎 ${ver || 'unknown'} 非 0.2.1 线——跳过 paint-list/path/theme 实跑断言（release 锚点落后）`);
  }
  if (!components.length) fail('组件探针全部失败——引擎产物或探针种子有异常');
  return { components, engineIds, gateDebt };
}

async function main() {
  mkdirSync(dst, { recursive: true });
  const wasmPath = join(dst, 'moonviz.wasm');
  const manifestPath = join(dst, 'engine-manifest.json');
  const markerPath = join(dst, 'ENGINE_LOCAL');

  // 本地集成模式（用户决策 2026-10-10：测试期不走下载，直接本地集成）：
  // `--local <path>` 写/更新标记；此后一切 sync（含 beforeBuildCommand / dev.sh
  // 的无环境变量调用）持续使用该本地构建—— rebuilding 不再被 Release 产物
  // 静默覆盖。删除标记文件即恢复 Release 锚定。
  const localArg = process.argv.indexOf('--local');
  if (localArg >= 0) {
    const p = process.argv[localArg + 1];
    if (!p) fail('--local 需要本地 wasm 路径（引擎 dev 构建产物）');
    writeFileSync(markerPath, p + '\n');
    console.log(`[sync-engine] 本地集成模式已记录（删除 ${markerPath} 恢复 Release 锚定）`);
  }
  // 模式：--release 显式声明生产打包；--dev / 裸跑 = dev 语义。
  // 用户决策 2026-11-17：**0.1.11 锚点已抛弃**——ENGINE_LOCAL 标记在场（本机安装/
  // dev 环境）时，--release 打包同样使用本地 dev 0.2 构建（醒目告警）；
  // 无标记的 CI 全新检出回落 GitHub Release 锚点（ENGINE_VERSION），不受影响。
  const mode = process.argv.includes('--release')
    ? 'release'
    : process.argv.includes('--dev') || localArg >= 0
      ? 'dev'
      : 'dev';
  const markerActive = existsSync(markerPath);
  const localPath = resolveLocalPath(markerPath, markerActive ? 'dev' : mode);
  if (mode === 'release' && markerActive) {
    console.warn('[sync-engine] ⚠ ENGINE_LOCAL 在场（本机安装）：本打包使用本地 dev 0.2 引擎——0.1.11 锚点已抛弃（2026-11-17 用户决策）');
  } else if (mode === 'release' && process.env.MOONVIZ_WASM_PATH) {
    console.warn('[sync-engine] ⚠ 生产构建：MOONVIZ_WASM_PATH 覆盖生效');
  }

  // 跳过判断：现存 wasm 的哈希必须与**当前锚点**一致（换工件类型如 gc→classic 时
  // 锚点变了，旧文件自然不匹配 → 重新下载；只比对 manifest 记录值会被旧产物骗过）。
  // 本地集成模式绕过跳过——本地构建可能刚被重构建，必须重新落盘+探针。
  let manifest = {
    version: ENGINE_VERSION,
    source: localPath ? `local: ${localPath}` : WASM_URL,
    releaseTag: localPath ? 'local-dev' : RELEASE_TAG,
  };
  let skipDownload = false;
  if (!localPath && existsSync(wasmPath)) {
    try {
      if (sha512Base64(readFileSync(wasmPath)) === WASM_SHA512) {
        skipDownload = true;
      }
    } catch { /* 读取异常 → 重新下载 */ }
  }

  let bytes;
  if (skipDownload) {
    bytes = readFileSync(wasmPath);
    console.log('[sync-engine] moonviz.wasm 已是目标版本，跳过下载');
  } else {
    const raw = await download(localPath, mode);
    const got = sha512Base64(raw);
    // 本地 dev 构建 sha 必然异于发布锚点：只提示不阻断，
    // 契约探针（导出面/模板/组件/会话计数）才是真正的守门员
    if (got !== WASM_SHA512 && !localPath) {
      fail(`wasm sha512 不匹配\n  期望 ${WASM_SHA512}\n  实际 ${got}`);
    }
    bytes = raw;
    writeFileSync(wasmPath, bytes);
    console.log(
      localPath
        ? `[sync-engine] moonviz.wasm ← 本地构建（sha512 ${got.slice(0, 24)}…，非发布锚点，探针把关）`
        : `[sync-engine] moonviz.wasm ← ${WASM_ASSET}（release ${RELEASE_TAG}，sha512 校验通过）`,
    );
  }
  manifest.wasm_sha512 = sha512Base64(bytes);

  let exports = null;
  try {
    exports = await instantiate(bytes);
  } catch (e) {
    // 只有「无法实例化」才是环境问题（降级为警告落文件）
    console.warn(`[sync-engine] 本机无法实例化 wasm（${e.message}）——产物已落盘但契约未验证`);
  }
  if (exports) {
    // 实例化成功后的探针失败 = 引擎产物回归（输出形状变了/导出缺失/模板漂移），
    // 必须硬失败退出——否则新 wasm 配旧 components.json 静默下游消费
    const { components, engineIds, gateDebt } = await contractProbe(exports, bytes);
    if (gateDebt.length) {
      console.warn(`[sync-engine] ⚠ ${gateDebt.length} 个组件在统一探针位置被 AgentGate 拒（多为 fill 宽组件的位置 artifact）：${gateDebt.join(', ')}——真实债请登记 agent.rs AGENT_GATE_DEBT`);
    }
    writeFileSync(join(dst, 'components.json'), JSON.stringify(components, null, 2) + '\n');
    manifest = {
      ...manifest,
      generatedAt: new Date().toISOString(),
      exports: REQUIRED_EXPORTS,
      inspection: INSPECTION_EXPORTS,
      session: SESSION_EXPORTS,
      templates: engineIds,
      components: components.length,
      node: process.version,
    };
    console.log(
      `[sync-engine] 契约探针通过：${REQUIRED_EXPORTS.length} 经典导出 / ${INSPECTION_EXPORTS.length} 检视 / ` +
      `${SESSION_EXPORTS.length} session API（open→lint→close 实跑）/ ${engineIds.length} 模板 / ${components.length} 组件`
    );
  }
  writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n');
}

main().catch((e) => fail(e.stack || String(e)));
