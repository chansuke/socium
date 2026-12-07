---
number: 36
title: 出力の途中で切れた応答を新しいroundで送り直し表示は残す
status: proposed
date: 2026-11-30
links:
- target: 16
  kind: amends
- target: 38
  kind: relates-to
---

# 出力の途中で切れた応答を新しいroundで送り直し表示は残す

## Context and Problem Statement

ADR 16 は、出力が 1 つでも届いた後に切れた応答を再試行しない。理由は、表示した出力が巻き戻ることと、tool の意図を保存した後なら二重に実行する危険があることだった。`bench/endurance.py` で同じ台本を 3 回ずつ実行すると、テキストの途中と tool の入力の途中で接続が切れる 3 つの場合のすべてで Socium だけが turn を失敗させた。Codex 0.171.0 と deepseek-harness 75539d934 はすべて最後まで終えた。`socium -p` では送り直す人もいない。途中で切れた応答をどう扱うかを決める。

## Decision Drivers

* 一時的な切断で、途中まで進んだ turn を失わない。
* 表示した出力を巻き戻さない。
* tool を二重に実行しない。
* 使った可能性のある request を使用量の記録から落とさない。

## Considered Options

* 切れた応答を 1 つの round として閉じ、新しい round で送り直す
* 同じ round の中で送り直す
* ADR 16 のまま、出力の途中では送り直さない

## Decision Outcome

Chosen option: 「切れた応答を 1 つの round として閉じ、新しい round で送り直す」。

* 対象は ADR 16 で再試行できるとした失敗と、応答の本文を受け取る途中の切断。待つ時間は 2・4・8 秒で、続けて 3 回まで送り直す。応答が 1 つ完了したら回数を 0 に戻す。待つ間も取り消せる。出力前の再試行 (ADR 16) とは別に数え、送り直した round でも、出力前の再試行を 5 回までできる。切れた応答の送り直しは、届いた出力にも料金がかかることがあるので、3 回のままにする。
* 最後の round で切れた応答は、次の round がないので送り直さない。送り直しの知らせを出さず、待たずに、provider の誤りを返す。
* 応答の終わりを表すイベントが届いた後に本文が切れたら、完了した応答として使い、送り直さない。終わりを表すイベントは、Anthropic の `message_stop`、Chat Completions の `[DONE]`、Responses の `response.completed` と `response.incomplete`、Gemini の `finishReason` とプロンプトが拒否された理由。終わりのイベントが届く前に切れた応答と、届いた応答の検査は変えない。
* 切れた応答は履歴に入れず、保存もしない。tool の意図の保存と実行は応答が完了した後なので、送り直しても tool は二重に実行されない。
* 表示した文字は残す。TUI は切れたことを知らせる行を挟み、新しい応答をその後に出す。client bridge は下書きに同じ知らせを挟む。`socium -p` の返答には完了した応答だけが入る。
* 切れた応答にも `RoundStarted` と `RoundFinished` がある。使用量は分からないので、`unreported_calls` に数える。round の上限にも数える。
* サブエージェントにも同じ規則を使う。親には途中の応答も知らせも渡さない。

### Consequences

* Good, because 出力の途中の切断から自動で回復する。
* Good, because Activity の項目は round ごとに別なので、切れた応答の項目が新しい応答で書き換わらない。
* Bad, because 切れた応答の出力にも料金がかかることがあり、同じ内容をもう一度生成する。
* Bad, because 実行中の会話欄には切れた応答が残るが、再起動後の会話欄には完了した応答だけが出る。
* Bad, because 接続が正常に閉じたのに応答の終わりの印がない場合は、今までどおり失敗する。

### Confirmation

信頼性テストで、途中まで出力して 2 回止まった後に完了すること、表示の順、round の番号、送り直した履歴が最初の request と同じことを、tool を使えるモデルと使えないモデルで確かめる。4 回続けて切れたら失敗することと、最後の round で切れたら、送り直しを知らせずに provider の誤りを返すことも確かめる。TUI の `interrupted-reply` シナリオで表示を確かめる。

ローカルのサーバーを使う 4 つの接続形式のテストで、応答の終わりのイベントの後に本文が切れても応答を使うことを確かめる。イベントの境目で切れた応答と、終わりのイベントの途中で切れた応答は、再試行できる失敗になる。使えない理由で終わった応答は、今までどおり拒否する。

`bench/endurance.py` の `closed-in-*` では、模擬モデルが request の履歴にある結果から次の手順を決める。結果が失われると、模擬モデルはその手順をもう一度頼む。2 回実行された手順があれば、その実行は不合格になる。request に依頼がなくなった実行も不合格になる。

## Pros and Cons of the Options

### 新しい round で送り直す

* Good, because 記録と使用量の数え方を変えずに済む。
* Bad, because 切れた応答も round の上限に数える。

### 同じ round の中で送り直す

* Good, because round の番号が進まない。
* Bad, because 二つの応答の block が同じ番号になり、Activity で混ざる。

### 出力の途中では送り直さない

* Good, because 表示にも料金にも重複がない。
* Bad, because 一時的な切断で turn 全体が失敗する。

## More Information

[ADR 16](0016-応答全体の期限をやめ接続と無通信の期限と出力前の再試行にする.md) の、出力の途中では再試行しないという決定を改める。
