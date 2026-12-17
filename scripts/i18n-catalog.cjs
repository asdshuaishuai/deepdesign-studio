#!/usr/bin/env node
/* i18n catalog builder：把「运行字典（HTML 注入块）」「gen-i18n.py T 表」「新增 UI 键」
 * 对账合并，产出仓库内两份事实源：
 *   scripts/i18n-full.json  — 全量 zh-CN 键清单（gen-i18n.py 的输入）
 *   scripts/i18n-extra.json — live-only 键的既有翻译移植 + 新增键翻译（ja,ko,en,fr）
 * 之后再跑 `python scripts/gen-i18n.py --write` 重建 HTML 注入块。
 * 重复 T 键、六语言键集合不一致都会让本工具非零退出（漂移必须显性）。 */
const fs=require('fs'),path=require('path');
const ROOT=path.resolve(__dirname,'..');
const html=fs.readFileSync(path.join(ROOT,'frontend','index.html'),'utf8');
const py=fs.readFileSync(path.join(ROOT,'scripts','gen-i18n.py'),'utf8');

/* ── 新增 UI 键（本次修复引入：确认框/文件过滤器/删除画板/相对时间/模板分组）── */
const NEW_ENTRIES={
  /* ── v0.5.0 更新日志（关于页；条目经 L() 出生即译）── */
  '设计文档流式生成：思考与正文边生成边排版，目录实时生长，Markdown 源码默认隐藏':['設計ドキュメントのストリーミング生成：思考と本文が即時排版され、目次もリアルタイム成長、Markdown ソースは既定で非表示','설계 문서 스트리밍 생성: 생각과 본문이 실시간 조판, 목차 실시간 성장, Markdown 소스 기본 숨김','Streaming design-doc generation: thinking and body render as they arrive, outline grows live, markdown hidden by default',"Génération en flux du document : pensée et corps mis en page en direct, plan en croissance, source Markdown masquée"],
  '一句话同步产出设计文档 + UI 说明；生成原型后自动抽取设计规范（DESIGN.md）':['一句话で設計ドキュメント+UI仕様を同時生成；プロトタイプ生成後にデザイン仕様（DESIGN.md）を自動抽出','한 문장으로 설계 문서+UI 명세 동시 생성; 프로토타입 생성 후 디자인 사양(DESIGN.md) 자동 추출','One line yields design doc + UI spec together; DESIGN.md auto-extracted after prototyping',"Une phrase produit document + spécification UI ; DESIGN.md extrait après prototypage"],
  '文档模式左栏改为文档目录（点击定位、滚动高亮）；生成原型时画布实时同步':['ドキュメントモードの左パネルが目次に（クリック移動・スクロール連動ハイライト）；プロトタイプ生成中はキャンバスがリアルタイム同期','문서 모드 왼쪽 패널이 목차로(클릭 이동, 스크롤 하이라이트); 프로토타입 생성 중 캔버스 실시간 동기화','Doc mode left rail becomes a document outline (click-to-scroll, scrollspy); canvas syncs live during builds','Le panneau gauche devient un plan du document (clic-scroll, surlignage) ; canevas synchronisé en direct'],
  'Agent 轨迹全量直播：全模式思考流式展示、完成后自动收缩；终态卡时序修复':['Agent 軌跡の完全ライブ配信：全モードで思考をストリーミング表示、完了後に自動収縮；終端カードの順序を修正','Agent轨迹 전체 라이브: 모든 모드에서思考 스트리밍, 완료 후 자동 축소; 종료 카드 순서 수정','Full live agent trace: streaming thinking in all modes, auto-collapsed when done; final-card ordering fixed',"Trace agent en direct : réflexion en flux dans tous les modes, repliée après ; ordre des cartes corrigé"],
  '引擎升级 0.1.10：genUI 建页第一层锚定，组合意图丢段可见（skipped）、变体错误即文档':['エンジン 0.1.10：genUI 第一層を固定、結合意図の欠落セグメント可視化（skipped）、バリアントエラーが文書化','엔진 0.1.10: genUI 1계층 고정, 복합 의도 누락 세그먼트 가시화(skipped), 변형 오류 문서화','Engine 0.1.10: genUI first-tier pinned, dropped combined-intent segments visible (skipped), variant errors as documentation','Moteur 0.1.10 : genUI premier niveau épinglé, segments perdus visibles (skipped), erreurs de variante documentées'],
  /* ── 首页能力 pills ── */
  '引擎门校验':['エンジンゲート検証','엔진 게이트 검증','Engine-gated','Portes moteur'],
  'DDP 单文件加密':['DDP 単一ファイル暗号化','DDP 단일 파일 암호화','DDP single-file encryption','DDP mono-fichier chiffré'],
  '前缀缓存':['プレフィックスキャッシュ','프리픽스 캐시','Prefix caching','Cache de préfixe'],
  '七语言界面':['7 言語 UI','7개 언어 UI','7-language UI','Interface en 7 langues'],
  /* ── 首页 · 书架（home 落地页改版）── */
  '灵光一闪，试试看！':['閃きを、試してみよう！','영감 한 번, 시험해 보세요!','A spark of inspiration — try it!','Un éclair d\'inspiration — essayez !'],
  '文档 · 原型 · 交互 · 规范':['ドキュメント · プロトタイプ · インタラクション · 仕様','문서 · 프로토타입 · 인터랙션 · 스펙','Docs · Prototypes · Interactions · Specs','Docs · Prototypes · Interactions · Specs'],
  '描述你要解决的问题。deepDesign 先写设计文档，再把它变成可交互原型——全程引擎门校验，产物落在同一份 .mbt.md。':['解決すべき課題と対象ユーザーを描くと、deepDesign がまず設計ドキュメントを書き、インタラクティブなプロトタイプに変えます。全工程でエンジニアリングゲートが検証し、成果物は同一の .mbt.md に蓄積されます。','해결할 문제와 대상을 묘사하면 deepDesign이 먼저 설계 문서를 쓰고 인터랙티브 프로토타입으로 바꿉니다. 전 과정이 엔진 게이트로 검증되고 산출물은 같은 .mbt.md에 쌓입니다.','Describe the problem and audience. deepDesign writes the design doc first, then turns it into an interactive prototype — engine-gated throughout, landing in one .mbt.md.',"Décrivez le problème visé. deepDesign écrit d'abord le document de design, puis le transforme en prototype interactif — validé par des portes moteur à chaque étape, le tout dans un seul .mbt.md."],
  '一句话描述你的产品…（⏎ 生成）':['一文で製品を描写…（⏎ 生成）','한 문장으로 제품을 묘사…(⏎ 생성)','Describe your product in one line… (⏎ to generate)','Décrivez votre produit en une phrase… (⏎ pour générer)'],
  '开始生成':['生成を開始','생성 시작','Generate','Générer'],
  '试试：':['試してみる：','사용해 보기:','Try:','Essayez :'],
  '「城市露营装备租赁小程序」':['「都市キャンプ用品レンタルminiアプリ」','「도시 캠핑 장비 대여 미니앱」','"Urban camping gear rental app"','«App de location de matériel de camping»'],
  '「健身打卡 App，绿色系」':['「フィットネス記録アプリ（グリーン系）」','「헬스 체크인 앱, 그린 계열」','"Fitness check-in app, green palette"','«App de suivi fitness, tons verts»'],
  '书架':['ブックシェルフ','책장','Shelf','Étagère'],
  '首页':['ホーム','홈','Home','Accueil'],
  '首页 · 书架':['ホーム · ブックシェルフ','홈 · 책장','Home · Shelf','Accueil · Étagère'],
  '历史与本地作品都在这里':['履歴とローカル作品はここに','히스토리와 로컬 작품이 모두 여기에','History and local works live here','Historique et œuvres locales ici'],
  '书架空空——从上面一句话开始，或打开一个 .ddp':['ブックシェルフは空です——上の一文から始めるか、.ddp を開いてください','책장이 비었습니다—위의 한 문장으로 시작하거나 .ddp를 여세요','Shelf is empty — start with a line above, or open a .ddp','Étagère vide — commencez par une phrase ci-dessus, ou ouvrez un .ddp'],
  '从书架移除（不删文件）':['ブックシェルフから除外（ファイルは削除しない）','책장에서 제외(파일은 삭제 안 함)','Remove from shelf (keeps the file)','Retirer de l\'étagère (fichier conservé)'],
  '已从书架移除（文件未删除）':['ブックシェルフから除外しました（ファイルは未削除）','책장에서 제외되었습니다(파일 미삭제)','Removed from shelf (file kept)','Retiré de l\'étagère (fichier conservé)'],
  '从模板开始':['テンプレートから始める','템플릿으로 시작','Start from a template','Commencer par un modèle'],
  '拒绝':['拒否','거부','Deny','Refuser'],
  /* ── Firelight 改名（标语/品牌）── */
  '火光把一闪而过的灵感，变成设计文档与可交互原型——全程引擎门校验，产物落在同一份 .mbt.md。':['火光が一瞬のひらめきを、設計ドキュメントとインタラクティブなプロトタイプに変えます。全工程でエンジンゲートが検証し、成果物は同一の .mbt.md に。','火光将一闪而过的灵感变成设计文档与可交互原型——全程引擎门校验，产物落在同一份 .mbt.md。','Firelight turns fleeting sparks into design docs and interactive prototypes — engine-gated throughout, landing in one .mbt.md.','Firelight transforme les éclairs d\'inspiration en documents de design et prototypes interactifs — validé par les portes moteur, le tout dans un seul .mbt.md.'],
  /* ── Figma 双向桥（P3）── */
  '导出 Figma 包…':['Figma パッケージを書き出す…','Figma 패키지 내보내기…','Export Figma package…',"Exporter le paquet Figma…"],
  '导入 Figma 选区 JSON…':['Figma 選択範囲 JSON を読み込む…','Figma 선택 JSON 가져오기…','Import Figma selection JSON…',"Importer la sélection Figma (JSON)…"],
  'Figma 包已导出（{n} 板）→ {dir}':['Figma パッケージ書き出し完了（{n} 板）→ {dir}','Figma 패키지 내보내기 완료({n}개 보드) → {dir}','Figma package exported ({n} boards) → {dir}',"Paquet Figma exporté ({n} planches) → {dir}"],
  'Figma 导入：{n} 条操作执行中…':['Figma 読み込み：{n} 操作を実行中…','Figma 가져오기: {n}개 작업 실행 중…','Figma import: running {n} ops…',"Importation Figma : {n} opérations en cours…"],
  'Figma 导入完成：成功 {okc}，拒绝 {failc}':['Figma 読み込み完了：成功 {okc}、拒否 {failc}','Figma 가져오기 완료: 성공 {okc}, 거부 {failc}','Figma import done: {okc} ok, {failc} rejected','Importation Figma terminée : {okc} OK, {failc} refusées'],
  '没有可导入的节点（全部不可见或为空）':['読み込み可能なノードがありません（非表示または空）','가져올 노드가 없습니다(모두 숨김 또는 빈)','No importable nodes (all hidden or empty)',"Aucun nœud importable (tous cachés ou vides)"],
  /* ── ACP 外接智能体 ── */
  '外部智能体（ACP）':['外部エージェント（ACP）','외부 에이전트(ACP)','External agents (ACP)','Agents externes (ACP)'],
  '内置管线':['内蔵パイプライン','내장 파이프라인','Built-in pipeline','Pipeline intégré'],
  '完整握手检测':['完全ハンドシェイク検査','전체 핸드셰이크 검사','Full handshake probe','Poignée de main complète'],
  '已验证':['検証済み','검증됨','Verified','Vérifié'],
  '已安装':['インストール済み','설치됨','Installed','Installé'],
  '未安装':['未インストール','미설치','Not installed','Non installé'],
  '默认':['デフォルト','기본','Default','Par défaut'],
  '权限请求':['権限リクエスト','권한 요청','Permission request','Demande de permission'],
  '外部智能体请求权限':['外部エージェントが権限を要求','외부 에이전트 권한 요청','External agent requests permission',"L'agent externe demande une permission"],
  '外部智能体执行中':['外部エージェント実行中','외부 에이전트 실행 중','External agent running','Agent externe en cours'],
  '外部智能体完成（未改动项目文件）':['外部エージェント完了（プロジェクトファイル未変更）','외부 에이전트 완료(프로젝트 파일 미변경)','External agent finished (no project file changes)','Agent externe terminé (aucun fichier modifié)'],
  '外部智能体完成——改动已回灌画布（AgentGate 校验）':['外部エージェント完了——変更をキャンバスへ還元（AgentGate 検証）','외부 에이전트 완료—변경을 캔버스에 재적용(AgentGate 검증)','External agent finished — changes re-applied to canvas (AgentGate)','Agent externe terminé — modifications réappliquées au canevas (AgentGate)'],
  /* ── ACP 审查修复补键（2026-11-17：probeAcp/runAcpPrompt/权限框/导入中止/直播行）── */
  '输出中…':['出力中…','출력 중…','Outputting…','Sortie…'],
  '输出':['出力','출력','Output','Sortie'],
  '先选择一个外部智能体':['先に外部エージェントを選択してください','먼저 외부 에이전트를 선택하세요','Select an external agent first',"Sélectionnez d'abord un agent externe"],
  '握手中…（npx 首次拉包最长 90s）':['ハンドシェイク中…（npx 初回取得は最大 90 秒）','핸드셰이크 중…(npx 최초 다운로드 최대 90초)','Handshaking… (npx first fetch can take up to 90s)','Poignée de main… (récupération npx initiale jusqu’à 90 s)'],
  '✓ 握手成功':['✓ ハンドシェイク成功','✓ 핸드셰이크 성공','✓ Handshake OK','✓ Poignée de main réussie'],
  '外部智能体启动失败：':['外部エージェントの起動に失敗：','외부 에이전트 시작 실패:','External agent failed to start:','Échec du démarrage de l’agent externe :'],
  'ACP 启动失败':['ACP 起動失敗','ACP 시작 실패','ACP startup failed','Échec du démarrage ACP'],
  '过半操作被门拒绝——中止导入':['過半数の操作がゲートで拒否——読み込みを中止','과반수 작업이 게이트에서 거부됨——가져오기 중단','Over half the ops were rejected by gates — import aborted','Plus de la moitié des opérations refusées par les gardes — import annulé'],
  '该请求无可拒绝选项——已应答取消':['拒否できる選択肢がありません——取消し応答を返しました','거절할 수 있는 옵션이 없습니다——취소 응답을 보냈습니다','No rejectable option in this request — replied cancelled','Aucune option refusable — réponse « annulé » envoyée'],
  '无可用选项':['利用可能な選択肢がありません','사용 가능한 옵션이 없습니다','No options available','Aucune option disponible'],
  '选择一项以继续':['続行するには選択してください','계속하려면 선택하세요','Pick one to continue','Choisissez une option pour continuer'],
  '外部智能体的改动与你的画布编辑冲突——已保留你的编辑，agent 结果未回灌':['外部エージェントの変更がキャンバス編集と競合——編集を保持し、エージェントの結果は未適用','외부 에이전트 변경이 캔버스 편집과 충돌——편집을 유지하고 에이전트 결과는 미적용','External agent changes conflict with your canvas edits — your edits kept, agent result not applied',"Les modifications de l'agent externe entrent en conflit avec vos éditions de canevas — éditions conservées, résultat de l'agent non appliqué"],
  /* ── NoNDesign 骨架移植（Rail/命令面板/运行胶囊/状态栏）── */
  '问 火光，或运行一个命令…':['火光に問うか、コマンドを実行…','火光에게 물하거나 명령 실행…','Ask Firelight, or run a command…',"Demandez à Firelight ou lancez une commande…"],
  'Agent 运行中 · 点击取消':['Agent 実行中 · クリックで取消','Agent 실행 중 · 클릭하여 취소','Agent running · click to cancel','Agent en cours · cliquer pour annuler'],
  '命令面板（⌘K）':['コマンドパレット（⌘K）','명령 팔레트（⌘K）','Command palette (⌘K)','Palette de commandes (⌘K)'],
  '切换深色 / 浅色模式':['ダーク/ライト切替','다크/라이트 전환','Toggle dark / light mode','Basculer sombre / clair'],
  '发送给 Agent':['Agent へ送信','Agent에 보내기','Send to Agent',"Envoyer à l'Agent"],
  /* ── Agent 取消能力 ── */
  '请求取消':['リクエスト取消','요청 취소','Cancel','Annuler'],
  '当前没有运行中的任务':['現在実行中のタスクはありません','현재 실행 중인 작업이 없습니다','No task is currently running','Aucune tâche en cours'],
  '已请求取消——当前步骤结束后停止，已完成部分保留':['取消をリクエストしました——現在のステップ終了後に停止し、完了済み部分は保持されます','취소를 요청했습니다——현재 단계 종료 후 중지되며 완료된 부분은 유지됩니다','Cancellation requested — stops after the current step; completed work is kept',"Annulation demandée — arrêt après l'étape en cours ; le travail effectué est conservé"],
  '取消请求失败：':['取消リクエスト失敗：','취소 요청 실패:','Cancellation request failed:','Échec de la demande d\'annulation :'],
  '已取消 · 已提交 {n} ops，已完成部分保留':['キャンセル済み · {n} ops を投入、完了済み部分は保持','취소됨 · {n} ops 커밋됨, 완료된 부분 유지','Cancelled · {n} ops committed, completed work is kept','Annulé · {n} ops soumis, travail effectué conservé'],
  /* ── 演示模式：未实现交互统一口径（2026-10-27 用户定名）── */
  '「{node}」是未实现交互——演示支持：跳转/返回/提示/改文字/切状态':['「{node}」は未実装のインタラクションです——デモ対応：遷移/戻る/通知/文字変更/状態切替','「{node}」은(는) 미구현 인터랙션입니다——데모 지원: 이동/뒤로/알림/텍스트 변경/상태 전환','{node} has an unimplemented interaction — demo supports: navigate/back/toast/set text/toggle state','{node} a une interaction non implémentée — démo gère : navigation/retour/toast/texte/bascule'],
  /* ── 文档阶段流式直播 ── */
  '思考中…':['思考中…','생각 중…','Thinking…','Réflexion…'],
  '思考':['思考','생각','Thinking','Réflexion'],
  '撰写中…':['作成中…','작성 중…','Writing…','Rédaction…'],
  /* ── 文档阶段轨迹增强 ── */
  '撰写文档':['ドキュメントを作成','문서 작성','Write document','Rédiger le document'],
  /* ── 文档目录（doc 模式左栏）── */
  '文档目录':['文書目次','문서 목차','Document Outline','Plan du document'],
  '设计文档为空——写入内容后，这里会显示章节目录':['設計ドキュメントが空です。内容を書くとここに目次が表示されます','설계 문서가 비어 있습니다. 내용을 작성하면 여기에 목차가 표시됩니다','The design document is empty — write something and its outline will appear here',"Le document de conception est vide — écrivez du contenu et son plan apparaîtra ici"],
  '本文档没有 Markdown 标题（#/##/###），无法生成目录':['Markdown 見出し（#/##/###）がないため目次を生成できません','Markdown 제목(#/##/###)이 없어 목차를 만들 수 없습니다','No Markdown headings (#/##/###) in this document — no outline available','Aucun titre Markdown (#/##/###) dans ce document — plan indisponible'],
  '设计规范暂无内容——保存或「从引擎抽取」后按顶层键导航':['デザイン仕様はまだ空です。保存または抽出するとトップレベルキーで移動できます','디자인 사양이 비어 있습니다. 저장 또는 추출 후 최상위 키로 이동합니다','Design spec is empty — save or extract to navigate by top-level keys',"La spécification de design est vide — enregistrez ou extrayez pour naviguer par clés de premier niveau"],
  '未保存的更改':['変更未保存','저장되지 않은 변경','Unsaved Changes','Modifications non enregistrées'],
  '当前文档有未保存的更改（含源码草稿），确定退出吗？':['未保存の変更（ソース草案を含む）があります。終了しますか？','저장되지 않은 변경(소스 초안 포함)이 있습니다. 종료할까요?','This document has unsaved changes (including source draft). Quit anyway?','Ce document a des modifications non enregistrées (brouillon source inclus). Quitter ?'],
  '当前文档有未保存的更改（含源码草稿），打开新文件将丢弃这些更改。':['未保存の変更（ソース草案を含む）があります。新しいファイルを開くと破棄されます。','저장되지 않은 변경(소스 초안 포함)이 있습니다. 새 파일을 열면 버려집니다.','This document has unsaved changes (including source draft). Opening a new file will discard them.','Ce document a des modifications non enregistrées (brouillon source inclus). Ouvrir un autre fichier les ignorera.'],
  '当前文档有未保存的更改（含源码草稿），新建将丢弃这些更改。':['未保存の変更（ソース草案を含む）があります。新規作成で破棄されます。','저장되지 않은 변경(소스 초안 포함)이 있습니다. 새 프로젝트를 만들면 버려집니다.','This document has unsaved changes (including source draft). Creating a new project will discard them.','Ce document a des modifications non enregistrées (brouillon source inclus). Un nouveau projet les ignorera.'],
  '继续编辑':['編集を続ける','계속 편집','Keep Editing',"Continuer l'édition"],
  '放弃更改':['変更を破棄','변경 사항 버리기','Discard Changes','Abandonner les modifications'],
  '删除画板':['ボードを削除','보드 삭제','Delete Board','Supprimer la planche'],
  '删除画板 {id}？（⌘Z 可撤销）':['ボード {id} を削除？（⌘Z で取り消せます）','보드 {id} 삭제? (⌘Z 실행 취소)','Delete board {id}? (Undo with ⌘Z)','Supprimer la planche {id} ? (⌘Z pour annuler)'],
  '至少保留一个画板':['少なくとも1つのボードを残してください','최소 하나의 보드는 남겨야 합니다','Keep at least one board','Gardez au moins une planche'],
  '画板 {id} 已删除':['ボード {id} を削除しました','보드 {id} 삭제됨','Board {id} deleted','Planche {id} supprimée'],
  'deepDesign 视觉文档':['deepDesign ビジュアル文書','deepDesign 비주얼 문서','deepDesign Visual Document','Document visuel deepDesign'],
  'HTML 原型':['HTML プロトタイプ','HTML 프로토타입','HTML Prototype','Prototype HTML'],
  'SVG 图形':['SVG グラフィック','SVG 그래픽','SVG Graphics','Graphique SVG'],
  '刚刚':['たった今','방금','Just now',"À l'instant"],
  '{n} 分钟前':['{n} 分前','{n}분 전','{n} min ago','il y a {n} min'],
  '{n} 小时前':['{n} 時間前','{n}시간 전','{n} h ago','il y a {n} h'],
  '{n} 天前':['{n} 日前','{n}일 전','{n} d ago','il y a {n} j'],
  '手机原型':['モバイル','모바일','Mobile','Mobile'],
  'Web 页面':['Web ページ','웹 페이지','Web Pages','Pages Web'],
  '桌面 / 自适应':['デスクトップ / アダプティブ','데스크톱 / 적응형','Desktop / Adaptive','Bureau / Adaptatif'],

  /* ── 设置「关于」页（全平台可见；macOS 另有系统级 About，版本同源 APP_VER）── */
  '关于':['について','정보','About','À propos'],
  '更新日志':['更新履歴','업데이트 로그','Changelog','Journal des modifications'],
  '引擎':['エンジン','엔진','Engine','Moteur'],
  '引擎版本':['エンジンバージョン','엔진 버전','Engine version','Version du moteur'],
  '集成模式':['統合モード','통합 모드','Integration mode',"Mode d'intégration"],
  '引擎来源':['エンジンソース','엔진 소스','Engine source','Source du moteur'],
  '开源感谢':['オープンソース謝辞','오픈소스 감사','Open Source Acknowledgements','Remerciements open source'],
  'AI 原生原型设计工具':['AI ネイティブプロトタイピングツール','AI 네이티브 프로토타이핑 도구','AI-native prototyping tool','Outil de prototypage IA natif'],
  '人类画布操作与 Agent 修改都经 MoonViz 引擎双门校验，回写同一份 .mbt.md 视觉文档；.ddp 是它的认证加密容器。':['キャンバス操作も Agent の変更も MoonViz エンジンの二重ゲートで検証され、同一の .mbt.md ビジュアル文書に書き戻されます。.ddp はその認証暗号化コンテナです。','캔버스 조작과 Agent 변경 모두 MoonViz 엔진의 이중 게이트로 검증되어 동일한 .mbt.md 비주얼 문서에 기록됩니다. .ddp는 해당 인증 암호화 컨테이너입니다.','Canvas edits and Agent changes are both validated by the MoonViz engine dual gates and written back to the same .mbt.md visual document; .ddp is its authenticated encrypted container.',"Les modifications du canevas comme celles de l'agent sont validées par les doubles gardes du moteur MoonViz puis réécrites dans le même document visuel .mbt.md ; .ddp en est le conteneur chiffré authentifié."],
  '本应用建立在开源社区之上——以上项目版权归各自作者所有。':['本アプリはオープンソースコミュニティの上に成り立っています。掲載プロジェクトの著作権はそれぞれの作者に帰属します。','이 앱은 오픈소스 커뮤니티 위에 세워졌습니다. 위 프로젝트의 저작권은 각 저자에게 있습니다.','This app stands on the open source community — the projects above remain the property of their respective authors.',"Cette application s'appuie sur la communauté open source — les projets listés restent la propriété de leurs auteurs respectifs."],
  '桌面应用框架（窗口 · 菜单 · 打包）':['デスクトップアプリフレームワーク（ウィンドウ・メニュー・パッケージング）','데스크톱 앱 프레임워크(창 · 메뉴 · 패키징)','Desktop app framework (windows · menus · packaging)',"Framework d'application bureau (fenêtres · menus · packaging)"],
  '进程内 WASM 引擎宿主':['インプロセス WASM エンジンホスト','인프로세스 WASM 엔진 호스트','In-process WASM engine host','Hôte moteur WASM intra-processus'],
  '视觉文档引擎（双门校验 · .mbt.md）':['ビジュアル文書エンジン（二重ゲート検証 · .mbt.md）','비주얼 문서 엔진(이중 게이트 검증 · .mbt.md)','Visual document engine (dual gates · .mbt.md)','Moteur de document visuel (doubles gardes · .mbt.md)'],
  'OpenAI 协议类型层':['OpenAI プロトコル型レイヤー','OpenAI 프로토콜 타입 레이어','OpenAI protocol type layer','Couche de types du protocole OpenAI'],
  'Rust 网络与序列化基座':['Rust のネットワーク・シリアライズ基盤','Rust 네트워크 · 직렬화 기반','Rust networking & serialization core','Socle réseau et sérialisation Rust'],
  '模型元数据快照（多预设对账）':['モデルメタデータスナップショット（複数プリセット照合）','모델 메타데이터 스냅샷(다수 프리셋 대조)','Model metadata snapshot (preset reconciled)','Instantané de métadonnées de modèles (préréglages réconciliés)'],
  'Linux 系统深浅色跟随':['Linux のシステム明暗テーマ追従','Linux 시스템 밝기 테마 따르기','Follows Linux system light/dark theme',"Suit le thème clair/sombre du système sous Linux"],

  /* ── 「关于」页更新日志条目（RELEASE_NOTES；顶端版本须等于 APP_VER，test_studio 检查 N）── */
  '修复双击编辑文字提交失败（影响所有用户）':['ダブルクリック編集のコミット失敗を修正（全ユーザーに影響）','더블클릭 텍스트 편집 커밋 실패 수정(모든 사용자 영향)','Fixed double-click text editing failing to commit (affected all users)',"Correction de l'échec de validation de l'édition par double-clic (affectait tous les utilisateurs)"],
  '版本号统一：仓库根 VERSION 文件为唯一事实源':['バージョン番号を統一：リポジトリ直下の VERSION ファイルが唯一の情報源','버전 번호 통일: 저장소 루트 VERSION 파일이 유일한 기준','Unified versioning: the repository-root VERSION file is the single source of truth',"Version unifiée : le fichier VERSION à la racine du dépôt est la source unique de vérité"],
  '引擎升级 0.1.8：多画板撤销修复':['エンジン 0.1.8 に更新：複数アートボードの取り消しを修正','엔진 0.1.8 업그레이드: 다중 아트보드 실행 취소 수정','Engine upgraded to 0.1.8: multi-artboard undo fix',"Moteur mis à jour en 0.1.8 : correction de l'annulation multi-planches"],
  '鸿蒙版首发；Linux 提供 deb 与 AppImage（玲珑下线）':['HarmonyOS 版を初公開。Linux は deb と AppImage を提供（linyaps 廃止）','HarmonyOS 버전 첫 공개; Linux는 deb 및 AppImage 제공(링롱폐지)','HarmonyOS debut; Linux ships deb and AppImage (linglong retired)','Première version HarmonyOS ; Linux fournit deb et AppImage (linglong abandonné)'],
  '闲置画板清扫：Agent run 前后自动清理空占位':['アイドルアートボードの清掃：Agent run の前後で空きプレースホルダーを自動削除','유휴 아트보드 정리: Agent 실행 전후로 빈 자리표시자 자동 정리','Idle artboard sweep: empty placeholders cleaned around Agent runs',"Nettoyage des planches inactives : les espaces réservés vides sont purgés autour des exécutions de l'agent"],
  '步数上限可调（200/500/1000/2000）':['ステップ上限を調整可能（200/500/1000/2000）','단계 상한 조정 가능(200/500/1000/2000)','Adjustable step limit (200/500/1000/2000)','Limite de pas ajustable (200/500/1000/2000)'],
  '演示模式与 Neu 主题修复':['デモモードと Neu テーマの修正','데모 모드 및 Neu 테마 수정','Demo mode and Neu theme fixes','Corrections du mode démo et du thème Neu'],
  '引擎升级 0.1.11：generate 必须携带 Agent 自己书写的设计规范（spec），缺省时显式拒绝并给出可编辑草案':['エンジン 0.1.11 へ更新：generate は Agent 自身が書いた設計仕様（spec）を必須とし、未指定時は明示的に拒否して編集可能な草案を返す','엔진 0.1.11 업그레이드: generate는 Agent가 직접 작성한 설계 규격(spec)을 필수로 요구하며, 없으면 명시적으로 거부하고 편집 가능한 초안을 제공','Engine 0.1.11: generate requires the design spec you wrote (spec=) — missing spec is rejected with an editable draft','Moteur 0.1.11 : generate exige la spécification de design rédigée par l’agent (spec) ; absente, elle est refusée avec un brouillon modifiable'],
  '交互与内容 QA 硬门：可交互组件无去向、占位符与 mock 数据缺口、空壳容器、热区相交与多 flow 冲突':['インタラクション／コンテンツ QA のハードゲート：行き先のない操作可能コンポーネント、プレースホルダーと mock データ欠落、空のコンテナ、ホットゾーン交差と複数 flow の競合','인터랙션·콘텐츠 QA 하드 게이트: 목적지 없는 상호작용 컴포넌트, 자리표시자와 mock 데이터 부족, 빈 컨테이너, 핫존 교차와 다중 flow 충돌','Interaction/content QA hard gate: unbound interactive components, placeholder & mock-data gaps, empty containers, overlapping hot zones and multi-flow conflicts','Verrou QA interaction/contenu : composants interactifs sans destination, lacunes de données fictives, conteneurs vides, zones cliquables qui se chevauchent'],
  '视觉可读性硬标准：对比度 4.5/3.0、纯黑深底禁令、组件不可见与选中态检测；超大圆角按 min(w,h)/2 钳制（不再出现极端椭圆）':['視覚可読性のハード基準：コントラスト 4.5/3.0、純黒・近黒背景の禁止、不可視コンポーネントと選択状態の検出；過大な角丸は min(w,h)/2 にクランプ（極端な楕円は出ない）','시각 가독성 하드 기준: 대비 4.5/3.0, 순흑·근흑 배경 금지, 보이지 않는 컴포넌트와 선택 상태 검출; 과대 라운드는 min(w,h)/2로 클램프(극단적 타원 없음)','Visual readability hard rules: contrast 4.5/3.0, no pure-black/near-black backgrounds, invisible-component and selected-state checks; oversized radii clamp to min(w,h)/2 (no extreme ellipses)','Règles de lisibilité : contraste 4,5/3,0, fonds noirs interdits, détection des composants invisibles et des états sélectionnés ; rayons trop grands limités à min(l,h)/2 (plus d’ellipses extrêmes)'],
  '空项目零种子起步（引擎能力探测，旧引擎自动回退种子）；收尾审查步数用尽按完成收尾，不再误报步数耗尽':['空プロジェクトはシードなしで開始（エンジン能力を検出、旧エンジンはシードへ自動フォールバック）；レビュー段階の予算切れは完了として締め、ステップ枯渇の誤報を廃止','빈 프로젝트는 시드 없이 시작(엔진 능력 감지, 구 엔진은 시드로 자동 폴백); 마무리 검토 단계 예산 소진은 완료로 처리하고 단계 소진 오탐 제거','Empty projects start with no seed board (engine capability probe, older engines fall back to seed); review-phase budget exhaustion now finishes as done instead of a false “steps exhausted”','Projet vide démarré sans planche germe (détection de capacité, repli automatique sur les anciens moteurs) ; budget de revue épuisé = fin normale, plus de faux « étapes épuisées »'],
  'AI 自动修复判据改为 canonical 文本比对（修复成功不再误报没有需要修复的视觉债）；右栏 Agent 指令与轨迹同栏加宽':['AI 自動修復の判定を canonical テキスト比較に変更（成功時に「修復不要」と誤報しない）；右パネルの Agent 指示と履歴を同一カラムに統合し幅を拡大','AI 자동 수정 판정을 canonical 텍스트 비교로 변경(성공 시 “수정할 시각 부채 없음” 오탐 제거); 오른쪽 Agent 지시와 타임라인을 한 칼럼으로 통합하고 확장','Auto-fix now compares canonical text (no more false “nothing to fix” after a successful fix); the right Agent column merges instructions and trace, and is wider','L’auto-correction compare désormais le texte canonique (plus de faux « rien à corriger ») ; la colonne Agent fusionne consignes et trace, et s’élargit'],

  /* ── Agent op → 人类行为字典（轨迹时间线；键 = Lfmt 简中模板，与 AGENT_OP_HUMAN 对账）── */
  '读取文档源码':['文書ソースを読み取り','문서 소스 읽기','Reading document source','Lecture de la source du document'],
  '浏览组件库':['コンポーネントライブラリを閲覧','컴포넌트 라이브러리 탐색','Browsing component library','Navigation dans la bibliothèque de composants'],
  '从模板创建画板 {name}':['テンプレートからボード {name} を作成','템플릿에서 보드 {name} 생성','Creating board {name} from template','Création de la planche {name} depuis un modèle'],
  '创建画板 {name}':['ボード {name} を作成','보드 {name} 생성','Creating board {name}','Création de la planche {name}'],
  '复制画板为 {id}':['ボードを {id} として複製','보드를 {id}(으)로 복제','Duplicating board as {id}','Duplication de la planche en {id}'],
  '删除画板 {id}':['ボード {id} を削除','보드 {id} 삭제','Deleting board {id}','Suppression de la planche {id}'],
  '在画板 {ab} 放置组件 {comp}':['ボード {ab} にコンポーネント {comp} を配置','보드 {ab}에 컴포넌트 {comp} 배치','Placing component {comp} in board {ab}','Placement du composant {comp} dans la planche {ab}'],
  '在画板 {ab} 移动节点 {node}':['ボード {ab} のノード {node} を移動','보드 {ab}의 노드 {node} 이동','Moving node {node} in board {ab}','Déplacement du nœud {node} dans la planche {ab}'],
  '在画板 {ab} 修改节点 {node}':['ボード {ab} のノード {node} を変更','보드 {ab}의 노드 {node} 수정','Updating node {node} in board {ab}','Modification du nœud {node} dans la planche {ab}'],
  '在画板 {ab} 删除节点 {node}':['ボード {ab} のノード {node} を削除','보드 {ab}의 노드 {node} 삭제','Deleting node {node} in board {ab}','Suppression du nœud {node} dans la planche {ab}'],
  '在画板 {ab} 复制节点 {node}':['ボード {ab} のノード {node} をコピー','보드 {ab}의 노드 {node} 복사','Copying node {node} in board {ab}','Copie du nœud {node} dans la planche {ab}'],
  '在画板 {ab} 调整 {node} 的图层顺序':['ボード {ab} の {node} のレイヤー順を調整','보드 {ab}에서 {node}의 레이어 순서 조정','Reordering layer {node} in board {ab}','Réordonnancement du calque {node} dans la planche {ab}'],
  '在画板 {ab} 翻转节点 {node}':['ボード {ab} のノード {node} を反転','보드 {ab}의 노드 {node} 뒤집기','Flipping node {node} in board {ab}','Retournement du nœud {node} dans la planche {ab}'],
  '在画板 {ab} 编组节点':['ボード {ab} でノードをグループ化','보드 {ab}에서 노드 그룹화','Grouping nodes in board {ab}','Groupement de nœuds dans la planche {ab}'],
  '在画板 {ab} 取消编组':['ボード {ab} でグループ化を解除','보드 {ab}에서 그룹 해제','Ungrouping nodes in board {ab}','Dégroupement dans la planche {ab}'],
  '在画板 {ab} 对齐节点':['ボード {ab} でノードを整列','보드 {ab}에서 노드 정렬','Aligning nodes in board {ab}','Alignement de nœuds dans la planche {ab}'],
  '为画板 {ab} 应用布局约束':['ボード {ab} にレイアウト制約を適用','보드 {ab}에 레이아웃 제약 적용','Applying layout constraint to board {ab}',"Application d'une contrainte de mise en page à la planche {ab}"],
  '在画板 {ab} 重设组件 {comp} 的样式':['ボード {ab} のコンポーネント {comp} のスタイルを再設定','보드 {ab}의 컴포넌트 {comp} 스타일 재설정','Restyling component {comp} in board {ab}','Restylisation du composant {comp} dans la planche {ab}'],
  '调整画板 {ab} 的尺寸':['ボード {ab} のサイズを変更','보드 {ab} 크기 조정','Resizing board {ab}','Redimensionnement de la planche {ab}'],
  '为画板 {ab} 生成响应式布局':['ボード {ab} のレスポンシブレイアウトを生成','보드 {ab}의 반응형 레이아웃 생성','Generating responsive layout for board {ab}',"Génération d'une mise en page responsive pour la planche {ab}"],
  '在画板 {ab} 为节点 {node} 添加交互':['ボード {ab} のノード {node} にインタラクションを追加','보드 {ab}의 노드 {node}에 인터랙션 추가','Adding interaction to node {node} in board {ab}',"Ajout d'une interaction au nœud {node} dans la planche {ab}"],
  '在画板 {ab} 移除节点 {node} 的交互':['ボード {ab} のノード {node} のインタラクションを削除','보드 {ab}의 노드 {node} 인터랙션 제거','Removing interaction of node {node} in board {ab}',"Suppression de l'interaction du nœud {node} dans la planche {ab}"],
  '在画板 {ab} 为节点 {node} 添加状态':['ボード {ab} のノード {node} に状態を追加','보드 {ab}의 노드 {node}에 상태 추가','Adding state to node {node} in board {ab}',"Ajout d'un état au nœud {node} dans la planche {ab}"],
  '切换节点 {node} 的状态':['ノード {node} の状態を切り替え','노드 {node}의 상태 전환','Switching state of node {node}',"Basculement de l'état du nœud {node}"],
  '建立画板 {a} 到 {b} 的跳转':['ボード {a} から {b} への遷移を設定','보드 {a}에서 {b}(으)로 이동 연결 설정','Linking board {a} to {b}','Création de la navigation de la planche {a} vers {b}'],
  '移除画板 {a} 到 {b} 的跳转':['ボード {a} から {b} への遷移を削除','보드 {a}에서 {b}(으)로 이동 연결 제거','Unlinking board {a} from {b}','Suppression de la navigation de la planche {a} vers {b}'],
  '应用主题 {t}':['テーマ {t} を適用','테마 {t} 적용','Applying theme {t}','Application du thème {t}'],
  '设置颜色令牌 {t}':['カラートークン {t} を設定','컬러 토큰 {t} 설정','Setting color token {t}','Définition du token de couleur {t}'],
  '自动修复画板 {ab} 的布局':['ボード {ab} のレイアウトを自動修正','보드 {ab}의 레이아웃 자동 수정','Auto-fixing layout of board {ab}','Correction automatique de la mise en page de la planche {ab}'],
  '清点画板':['ボード一覧を取得','보드 목록 조회','Listing boards','Liste des planches'],
  '查看跳转连线':['遷移ワイヤを確認','이동 연결 확인','Checking navigation flows','Vérification des flux de navigation'],
  '浏览模板库':['テンプレートライブラリを閲覧','템플릿 라이브러리 탐색','Browsing template library','Navigation dans la bibliothèque de modèles'],
  '查看设计令牌':['デザイントークンを確認','디자인 토큰 확인','Checking design tokens','Vérification des tokens de design'],
  '查看主题清单':['テーマ一覧を取得','테마 목록 조회','Listing themes','Liste des thèmes'],
  '查询引擎操作清单':['エンジン操作一覧を取得','엔진 작업 목록 조회','Listing engine operations','Liste des opérations du moteur'],
  '检查画板 {ab} 的规范':['ボード {ab} の規範をチェック','보드 {ab} 규범 검사','Linting board {ab}','Vérification des règles de la planche {ab}'],
  '评审画板 {ab} 的设计':['ボード {ab} のデザインをレビュー','보드 {ab} 디자인 검토','Reviewing design of board {ab}','Revue du design de la planche {ab}'],
  '查询画板 {ab} 的信息':['ボード {ab} の情報を照会','보드 {ab} 정보 조회','Querying board {ab}','Interrogation de la planche {ab}'],
  '推断画板 {ab} 的设计规律':['ボード {ab} のデザイン傾向を推測','보드 {ab}의 디자인 패턴 추론','Inferring design patterns of board {ab}','Inférence des motifs de design de la planche {ab}'],
  '读取画板 {ab} 的规格':['ボード {ab} の仕様を読み取り','보드 {ab} 사양 읽기','Reading spec of board {ab}','Lecture des spécifications de la planche {ab}'],
  '检查画板 {ab} 的缺失项':['ボード {ab} の欠落項目をチェック','보드 {ab} 누락 항목 검사','Finding gaps in board {ab}','Recherche des manques dans la planche {ab}'],
  '查看画板 {ab} 的状态':['ボード {ab} の状態を確認','보드 {ab}의 상태 확인','Checking states of board {ab}','Vérification des états de la planche {ab}'],
  '查看画板 {ab} 的交互':['ボード {ab} のインタラクションを確認','보드 {ab}의 인터랙션 확인','Checking interactions of board {ab}','Vérification des interactions de la planche {ab}'],
  '导出画板 {ab} 为 SVG':['ボード {ab} を SVG にエクスポート','보드 {ab}를 SVG로 내보내기','Exporting board {ab} as SVG','Export de la planche {ab} en SVG'],
  '导出 HTML 原型':['HTML プロトタイプをエクスポート','HTML 프로토타입 내보내기','Exporting HTML prototype','Export du prototype HTML'],
  '提取画板 {ab} 的设计系统':['ボード {ab} のデザインシステムを抽出','보드 {ab}의 디자인 시스템 추출','Extracting design system of board {ab}','Extraction du design system de la planche {ab}'],
  '在画板 {ab} 模拟点击':['ボード {ab} でタップをシミュレート','보드 {ab}에서 탭 시뮬레이션','Simulating tap in board {ab}','Simulation de tap dans la planche {ab}'],
  '测量页面性能':['ページ性能を測定','페이지 성능 측정','Benchmarking page performance','Mesure des performances de la page'],
  /* ── engine-0.2.1 能力接入口（动效预览 / 原型测试）── */
  '动效预览':['アニメプレビュー','모션 미리보기','Motion preview','Aperçu d\'animation'],
  '清除预览':['プレビューを消去','미리보기 지우기','Clear preview','Effacer l\'aperçu'],
  '动效已预览并复制 CSS':['アニメをプレビューし CSS をコピーしました','모션 미리보기 후 CSS를 복사했습니다','Motion previewed and CSS copied','Animation prévisualisée et CSS copié'],
  '原型测试（引擎断言）':['プロトテスト（エンジン断言）','프로토테스트(엔진 단언)','Prototype test (engine asserts)','Test de prototype (assertions moteur)'],
  '运行':['実行','실행','Run','Exécuter'],
  '关闭':['閉じる','닫기','Close','Fermer'],
  /* ── engine-0.2.1 变体/协作/矢量路径入口 ── */
  '派生变体':['バリアントを派生','변형 파생','Fork variant','Dériver une variante'],
  '变体评分':['バリアント評価','변형 점수','Variant scores','Scores de variantes'],
  '合并变体到当前画板…':['バリアントを現在のボードへ統合…','변형을 현재 보드로 병합…','Merge variant into current board…','Fusionner la variante dans la planche courante…'],
  '合并变体':['バリアントを統合','변형 병합','Merge variant','Fusionner la variante'],
  '协作合并（多 Agent）':['協調マージ（マルチエージェント）','협업 병합(멀티 에이전트)','Collaboration merge (multi-agent)','Fusion collaborative (multi-agent)'],
  '矢量路径':['ベクターパス','벡터 경로','Vector path','Chemin vectoriel'],
  '写入文档':['ドキュメントへ書き込み','문서에 쓰기','Write to document','Écrire dans le document'],
  '合并':['統合','병합','Merge','Fusionner'],
};

/* ── 解析 HTML 运行字典（注入块 = I18N_DICT['xx']={json} 行）── */
const langs=['zh-TW','zh-HK','en','ja','ko','fr'];
const live={};
for(const m of html.matchAll(/I18N_DICT\['(zh-TW|zh-HK|en|ja|ko|fr)'\]=(\{.*?\});/g)){
  live[m[1]]=JSON.parse(m[2]);
}
const missingLang=langs.filter(l=>!live[l]);
if(missingLang.length){console.error('FATAL 运行字典缺语言对象：'+missingLang);process.exit(1);}
const keysets=langs.map(l=>new Set(Object.keys(live[l])));
const base=keysets[0];
if(keysets.some(s=>s.size!==base.size||[...base].some(k=>!s.has(k)))){
  console.error('FATAL 六语言运行字典键集合不一致');process.exit(1);
}

/* ── 解析 gen-i18n.py T 表键（每行形如 "键":(...)，）── */
const tKeys=[];const dup=[];
for(const m of py.matchAll(/^\s*"((?:[^"\\]|\\.)*)":\(/gm)){
  let k;try{k=JSON.parse('"'+m[1]+'"');}catch{continue;}
  if(tKeys.includes(k))dup.push(k);else tKeys.push(k);
}
if(dup.length){console.error('FATAL T 表重复键（后者静默遮蔽前者）：\n  '+dup.join('\n  '));process.exit(1);}

/* ── live-only 键：把现有翻译移植进 extra，防重建时丢译 ── */
const tSet=new Set(tKeys);
const extra={};
let ported=0;
for(const k of Object.keys(live['en'])){
  if(tSet.has(k))continue;
  extra[k]=[live['ja'][k],live['ko'][k],live['en'][k],live['fr'][k]];
  ported++;
}
for(const[k,v]of Object.entries(NEW_ENTRIES)){
  if(extra[k])console.warn('WARN 新增键已存在于 live 移植：'+k);
  extra[k]=v;
}

/* ── 全量 catalog：live ∪ T ∪ extra（SKIP 由 gen-i18n.py 处理）── */
const all=[...new Set([...Object.keys(live['en']),...tKeys,...Object.keys(extra)])].sort();

/* ── 无翻译落点检查：不在 T 也不在 extra 的键将退回 zh 原文 ── */
const noTrans=all.filter(k=>!tSet.has(k)&&!extra[k]);
if(noTrans.length){console.warn('WARN 以下键无翻译来源（将回退 zh 原文）：\n  '+noTrans.join('\n  '));}

fs.writeFileSync(path.join(ROOT,'scripts','i18n-full.json'),JSON.stringify({all},null,1)+'\n');
fs.writeFileSync(path.join(ROOT,'scripts','i18n-extra.json'),JSON.stringify(extra,null,1)+'\n');
console.log(`catalog: ${all.length} keys | live=${Object.keys(live['en']).length} T=${tKeys.length} ported=${ported} new=${Object.keys(NEW_ENTRIES).length} extra=${Object.keys(extra).length}`);
