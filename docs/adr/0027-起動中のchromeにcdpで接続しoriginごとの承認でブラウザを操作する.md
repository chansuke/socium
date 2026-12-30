---
number: 27
title: 起動中のChromeにCDPで接続しoriginごとの承認でブラウザを操作する
status: accepted
date: 2026-11-20
---

# 起動中のChromeにCDPで接続しoriginごとの承認でブラウザを操作する

## Context and Problem Statement

Socium のモデルは web のページを開けない。作った画面の確認、ログインが要るページの参照、コンソールのエラーの確認を、利用者が代わりに行っている。

エージェントの製品には、専用のプロファイルでブラウザを起動するものがある。そのブラウザには利用者のログインも拡張もなく、利用者はログインをやり直すことになる。操作のたびにスクリーンショットをモデルへ送る方式は、1 手ごとに画像の往復が入る。

一方、ブラウザはサンドボックスの外にある。そこから 2 つの危険が生じる。

* 利用者がログインしたサイトでは、モデルは利用者として振る舞える。ページの内容は信頼できない入力で、モデルへの指示が書かれていることがある ([docs/threat-model.md](../threat-model.md))。
* モデルが書いたページの JavaScript は、ブラウザの中で動く。Socium のコマンドはネットワークに出られないが、ページはワークスペースの内容を外へ送れる。origin の承認は移動だけを見るので、ページの中からの通信は止められない。

また、サンドボックスの中では待ち受けるソケットを作れないので、モデルは開発用のサーバーを自分で起動できない。

利用者がふだん使うブラウザと、作った画面を確かめるブラウザをモデルが操作する方法と、その範囲を決める。

## Decision Drivers

* 利用者がふだん使うプロファイル (ログイン、拡張) をそのまま使える。
* 作った画面を、利用者がサーバーを起動しなくても確かめられる。
* 1 手ごとの往復と、モデルへ送る量が少ない。
* ワークスペースの内容を、ブラウザ経由で外へ送らせない。
* モデルが Socium 自身の承認の画面を操作できない。
* 有効にする口はモデルから書けない設定に限る ([ADR 12](0012-サンドボックスを広げる口をモデルから書けない設定ファイルに限る.md))。
* 接続形式ごとの組み込みの tool の違いを、core に持ち込まない。

## Considered Options

* 起動中の Chrome に、Chrome DevTools Protocol (CDP) で接続する
* 拡張と native messaging で接続する
* Socium が専用のプロファイルで Chrome を起動する
* 外部の MCP サーバー (chrome-devtools-mcp) に任せる

## Decision Outcome

Chosen option: 「起動中の Chrome に CDP で接続する」を web のサイトのために使い、「専用のプロファイルで起動する」を作った画面の確認と隔離のために併せて持つ。利用者のプロファイルに届く方法は CDP での接続と拡張の 2 つで、CDP での接続は配布物を増やさずに済む。作った画面は、外と通信できない Chrome でなければ安全に開けない。

所有者は 2026-11-20 に、CDP での接続を主とすることを承認した。

#### 目標とする範囲

2026-12-30 の時点で Claude Code と Codex が文書に記す機能のうち、次を満たす。

| 機能 | Claude Code | Codex | Socium |
|---|---|---|---|
| ページを開き、読み、クリックと入力をする | あり | デスクトップのアプリだけ | あり |
| ふだんのブラウザのログインを使う | 拡張 | 拡張 | CDP での接続 |
| 別のプロファイルのブラウザ | なし | あり | あり |
| サイトごとに尋ね、許可を持つ | あり | あり | origin ごと。「読む」と「操作する」を分ける |
| 常に許可、常に断るサイト | あり | あり | `config.toml` に書く |
| コンソールと通信の記録 | あり | あり | あり |
| スクリーンショット | あり | あり | あり |
| ファイルの送信 | あり | 拡張であり | 毎回尋ねる |
| JavaScript の実行 | 文書に記載なし | 開発者向けの設定で可 | 作業用の Chrome だけ |
| サーバーなしで作った画面を開く | 記載なし | あり | あり |
| ダウンロード | 記載なし | あり | なし |
| 操作の録画 (GIF) | あり | 記載なし | なし |
| Chrome 以外のブラウザ | Chromium 系 | Chromium 系 | なし |

#### 2 つの Chrome

| | 作業用 | web 用 |
|---|---|---|
| 開くもの | ワークスペースのファイル、`localhost` | それ以外の origin |
| プロファイル | 毎回新しい | `attached`: ふだんの Chrome。`isolated`: Socium 専用 |
| 外との通信 | できない | できる |
| 接続 | パイプ | `attached` は WebSocket、`isolated` はパイプ |
| 表示 | 画面なし | 画面あり |

* 行き先の origin で、どちらの Chrome を使うかを Socium が決める。モデルは選べない。web 用の Chrome では、`localhost`、ループバック、プライベートなアドレスを開かない。必要な社内のサイトは `browser.allow_origins` に書く。
* Socium が起動する Chrome には待ち受けるポートを開かせず、環境変数は作り直す。Chrome 自身のサンドボックスは外さない。
* 接続と操作は Socium の親プロセスが行い、サンドボックスの子プロセスには渡さない。

#### 有効化

* `config.toml` の `[browser]` で有効にする。既定は無効である。有効にすると、作業用の Chrome が使える。Chrome は最初に使うときに起動する。
* web 用の Chrome には、加えてセッションごとの有効化が要る。TUI の `/browser` か起動の引数で行い、クライアントとのやり取りには有効化の命令を置かない。デスクトップの操作 ([ADR 28](0028-デスクトップ操作をホスト上の有効化とアプリ単位の許可に限って認める.md)) と同じ理由による。有効化を変えても、送る tool の一覧は変わらない。
* `attached` では、利用者が `chrome://inspect/#remote-debugging` で接続の受け付けを有効にする。Chrome は接続のたびに許可を尋ね、操作されている間はバナーを表示する。接続先は、プロファイルのディレクトリの `DevToolsActivePort` から読む。接続はセッションの間保つ。

#### 作業用の Chrome

* 外との通信は、名前解決を閉じる起動の引数で断つ。CDP で通信を止める方法は、WebSocket とビーコンが漏れるので頼らない。WebRTC は別の引数で断つ。
* ワークスペースのファイルは、`http://workspace.localhost` への要求に Socium が CDP で答えて渡す。ポートは開かない。渡すのは指定したディレクトリの下だけで、`approval.sensitive` に合うファイル、`.git`、`.socium` は渡さない。
* ワークスペースのファイルだけを開くときは、`localhost` への通信も断つ。届く先は起動の引数で決まるので、ワークスペースと `localhost` の間を移るときは Chrome を起動し直す。開いていたタブは閉じ、そのことをモデルに伝える。ページの中のリンクでは移れない。
* `localhost` は、利用者がサンドボックスの外で起動したサーバーを開くためにある。対象は `localhost`、`*.localhost`、`127.0.0.1`、`[::1]` で、ポートは問わない。Socium のゲートウェイの origin には移らせない。ゲートウェイはすべての応答に `Socium-Gateway` ヘッダを付け、Socium はこのヘッダのある応答をページに渡さない。ポートは設定で変わり、別の Socium が起動したものもあるので、番号では見分けない。ページの中からゲートウェイへ送られた命令は、トークンがないのでゲートウェイが断る。
* 外の部品や API を使うページのために、`browser.local_connect` に挙げたホストへの通信を許せる。断った通信の行き先は、モデルに返す。私有アドレスへの通信の前に Chrome が出す確認は、画面のない Chrome では必ず拒否になるので切り、届く先は起動の引数だけで決める。
* ワークスペースのファイルと `localhost` は、開くことも操作することも尋ねない。ログインも外への通信もないためである。Claude Code も、手元の開発用サーバーとプロジェクトのファイルには承認を求めない。所有者は 2026-12-30 に、Claude Code と同じにすると決めた。

#### web 用の Chrome

* モデルが触れられるのは、Socium が開いたタブと、そこから開いたタブだけである。利用者のタブは対象にしない。
* 新しいタブを止めるために、ブラウザの全体で新しいタブの知らせを受ける。Socium のタブから開いたもの以外は、内容を見ずにすぐ手放す。
* 承認は origin ごとに行う。許可していない origin へ移るときは、通信が出る前に止め、URL の全体を見せて尋ねる。リンク、リダイレクト、フォーム、新しいタブで移る場合も同じである。
* 許可は「読む」と「操作する」の 2 段とする。読むは、開くこと、観測、スクロール、スクリーンショット、記録の参照である。選択肢に「このセッション中はこの origin を許可」を置く。`browser.allow_origins` に挙げた origin は尋ねない。`browser.deny_origins` に挙げた origin は尋ねずに断る。
* ページに埋め込まれた他の origin のフレームは、表示はするが、読むことと操作することにはその origin の許可が要る。スクリーンショットでは、許可のないフレームを塗りつぶす。
* Socium のゲートウェイの origin と、モバイル向けに公開した origin へは、承認の有無にかかわらず移らせない。そこには承認のボタンがある。
* 開けるのは `http` と `https` だけである。`file:`、`chrome:`、`javascript:`、`data:` へは移らせない。
* パスワードの欄には入力せず、その値も返さない。ログインは利用者に頼む。
* ダウンロードは受け付けない。ファイルの送信はワークスペースの中のファイルに限り、中身と送り先を示して毎回尋ねる。`approval.sensitive` に合うファイルは送らない。
* 承認をすべて省く起動の引数 ([ADR 20](0020-dangerously-skip-permissionsで承認をすべて省く実行を起動の引数に限って許す.md)) は、web 用の Chrome を対象にしない。
* 答える人がいない実行では、作業用の Chrome と、`isolated` で `browser.allow_origins` の origin だけを使える。
* 組み込みのサブエージェントにはブラウザの tool を渡さない。利用者が定めた種類は、tool の一覧に挙げれば作業用の Chrome だけを使える。

#### 観測と操作

* ページの観測はアクセシビリティのツリーを文字にして返す。各要素に参照の名前を付け、操作はその名前か、画面の座標で指定する。参照は、ページが移るまで変えない。1 回に返す文字数には上限を置く。
* 観測は文字なので、`vision` のないモデルにも出す。スクリーンショットは `vision` のあるモデルが求めたときだけ返す ([ADR 26](0026-tool結果に画像を持たせファイルに保存して参照で渡す.md))。
* クリックの前に、その位置の一番上にある要素が対象か、その中の要素であることを確かめる。別の要素が覆っていたら断り、覆っている要素を伝える。
* 文字は 1 回の入力として渡す。キーの割り当てや日本語入力の状態に影響されない。
* 操作の結果には、変わった URL と題名を添える。待機はページの読み込みと通信の静止の通知で終え、上限を置く。
* ページから得た文字には、信頼できない内容であることを示す注記を付けてモデルへ返す。コンソールと通信の記録では、認証情報らしい値を伏せる。
* `confirm` と `prompt` は取り消す。モデルが `on_dialog` で選んだときだけ、その呼び出しの間は承諾する。`alert` は閉じて先へ進む。どれも文面と答えをモデルに返す。
* 作業用の Chrome でページを見たことは、ターンの終わりに求める検証として数える。ただし、そのターンで編集したコードのすべてを、いまの内容でページが読み込んだときに限る。
* cookie とストレージを返す操作は作らない。

#### モデルとのやり取り

* core の tool は 2 つとする。`browser` は操作の並びを受けて順に実行し、途中で失敗したら残りを実行しない。`browser_files` は、ワークスペースのどのディレクトリを作業用の Chrome で開くかを受け持つ。
* `browser` の操作の名前は、Anthropic の `browser_toolset_20260801` に合わせる。
* `models.toml` の `features` に `browser_use` のあるモデルには、`browser` をこの組み込みの tool に差し替えて送る。その他のモデルには通常の tool として送る。続いた呼び出しをまとめ、送るときに分けるやり方と、会話の履歴の形は、ADR 28 の `computer` と同じにする。
* JavaScript の実行は、作業用の Chrome のページだけで受け付ける。web 用のタブでは断る。

### Consequences

* Good, because 利用者のログインと拡張をそのまま使え、ログインのやり直しが要らない。
* Good, because 作った画面を、サーバーも承認もなしに確かめられ、その内容は外へ出ない。
* Good, because 観測が文字なので、画像の往復なしに操作を続けられる。画像を読めないモデルでも使える。
* Good, because 許可していない origin へ URL に載せて送る経路は、承認で人の目を通る。
* Bad, because web 用の Chrome では、モデルはネットワークに出られる。許可した origin のフォームには、ワークスペースの内容も入力できる。「コマンドはネットワークに出られない」という保証は、ここには及ばない。脅威モデルに加える。
* Bad, because `attached` で認める接続は、Chrome のすべてのタブと cookie に届く。モデルを Socium のタブに留めるのは Socium の確認だけで、Chrome の仕組みではない。
* Bad, because `attached` では Chrome のバナーと接続のたびの確認が出る。
* Bad, because 許可した origin の中では、モデルは利用者として操作できる。送信や購入のような操作を、origin の許可より細かくは区別しない。確実に見分ける方法がないためで、所有者は 2026-12-30 にこれを認めた。
* Bad, because `localhost` を開くと、ページは同じマシンの他のポートにも接続を試みられる。認証のない手元のサービスは、モデルが尋ねずに読み、操作できる。
* Bad, because モデルが書いた JavaScript が、ホストの Chrome で動く。Chrome のサンドボックスの欠陥までは防げない。
* Bad, because 透明にした文字のように、人には見えずモデルには読める文がある。
* Bad, because ページは、確認とクリックの間にも変わりうる。X11 のように占有して一体で行う方法はない。
* Bad, because 対応するのは Chrome だけである。Firefox は扱わない。

### Confirmation

CDP のやり取りは、記録した通信を返すテスト用の相手で確かめる。実際の Chrome を起動するテストでは、次を確かめる。

* 作業用の Chrome のページから、`fetch`、画像、WebSocket、ビーコン、先読み、ワーカー、WebRTC のどれでも、外のホストに届かない。IP アドレスで指定した場合と、ループバックも含める。
* 渡さないと決めたファイルが、シンボリックリンクを経ても渡らない。
* 許可していない origin への移動が、直接、リンク、リダイレクト、フォーム、新しいタブのどれでも、通信が出る前に止まって尋ねる。先に描画しておく仕組み (prerender) でも同じことを確かめる。
* ゲートウェイの origin を常に断る。セッション中の許可が 1 つの origin だけを覆う。「読む」の許可では操作できない。
* 利用者のタブと、利用者が新しく開いたタブに触れない。Socium が落ちても、利用者のタブが止まったままにならない。
* 覆われた要素へのクリックと、許可のないフレームへのクリックを断る。
* ゲートウェイからの命令では、web 用の Chrome を有効にできない。

`attached` は、実機のふだんの Chrome と実モデルを使い、通しで確かめる。

## Pros and Cons of the Options

### 起動中の Chrome に CDP で接続する

* Good, because 利用者のプロファイルをそのまま使える。配布物は Socium だけで済む。
* Bad, because Chrome 144 以降に限る。バナーと確認は消せない。

### 拡張と native messaging で接続する

* Good, because バナーが出ず、サイトごとの権限を拡張の仕組みで持てる。Firefox にも広げられる。Claude Code と Codex はこの方法を使う。
* Bad, because 拡張の配布、審査、更新を続ける必要がある。

### Socium が専用のプロファイルで Chrome を起動する

* Good, because 利用者のログインに触れず、起動の引数で外との通信を断てるので、信頼できないページとローカルの確認に向く。
* Bad, because 利用者のログインと拡張を使えない。この方法だけではふだん使うプロファイルを使うという要求を満たさない。

### 外部の MCP サーバーに任せる

* Good, because Socium に実装が要らない。MCP の接続が入れば、設定だけで使える。
* Bad, because 承認が tool の単位になり、origin ごとには尋ねられない。サーバーを起動する Node も要る。

## More Information

Chrome 136 以降、既定のプロファイルではデバッグ用の起動引数が無視される ([Changes to remote debugging switches](https://developer.chrome.com/blog/remote-debugging-port))。起動中の Chrome への接続は Chrome 144 以降で使える ([Auto-connect](https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect.md.txt)、[Chrome DevTools MCP の記事](https://developer.chrome.com/blog/chrome-devtools-mcp-debug-your-browser-session))。`DevToolsActivePort` を読む方法は、[Chrome DevTools MCP の実装](https://github.com/ChromeDevTools/chrome-devtools-mcp/blob/main/src/BrowserManager.ts)で確かめた。

製品の機能は、Claude Code の [Chrome](https://code.claude.com/docs/en/chrome) と [Desktop](https://code.claude.com/docs/en/desktop) の文書と、Codex の [Browser](https://learn.chatgpt.com/docs/browser) と [Browser extension](https://learn.chatgpt.com/docs/chrome-extension) の文書で確かめた。組み込みの tool は [Browser use tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/browser-use-tool) による。

2026-12-30 に、使い捨てのプロファイルの Chrome 156 で試作し、次を確かめた。

* 移動を CDP で止めると、直接、302、リンク、新しいタブ、フォーム、`location`、`iframe`、`meta refresh` のどれも、許可していないサーバーに 1 つも届かなかった。
* ページの中からの通信を CDP で止めても、WebSocket、ワーカーの WebSocket、ビーコン、先読みは届いた。名前解決を閉じると、試した 13 の経路のどれも届かなかった。
* 名前解決を閉じても、WebRTC の UDP は 5 個届いた。`--webrtc-ip-handling-policy=disable_non_proxied_udp` を足すと、5 回とも 0 個だった。綴りの似た `--force-webrtc-ip-handling-policy` では防げなかった。
* Socium のタブだけに接続すると、新しいタブで開いたページが許可していないサーバーに届いた。ブラウザの全体で新しいタブの知らせを受けると、4 つの開き方のどれも届かなかった。その間、利用者のタブは普段どおりに開けた。
* CDP で渡したファイルのページは、モジュール、`fetch`、安全なコンテキストのどれも使えた。
* 観測には `display: none` の文は出ず、`opacity: 0` の文は出た。別のサイトのフレームの中身は、フレームごとに接続しないと出なかった。
* 日本語と絵文字は、1 回の入力として正確に入った。
* `attached` の接続では、「すべての保存データ、cookie に届く」ことを示す確認が Chrome に出た。

web とモバイルのクライアントは [docs/clients.md](../clients.md)。
