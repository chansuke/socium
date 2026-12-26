---
number: 40
title: 推論を返すモデルを名指しFireworksにつなぐ
status: proposed
date: 2026-12-26
links:
- target: 6
  kind: amends
- target: 14
  kind: amends
- target: 23
  kind: amends
- target: 34
  kind: relates-to
---

# 推論を返すモデルを名指しFireworksにつなぐ

## Context and Problem Statement

Fireworks AI は GLM、Kimi、DeepSeek、MiniMax、Qwen などのモデルを、OpenAI Chat Completions 互換の口で出している。ADR 23 の `socium models import fireworks-ai` で取り込めたが、次の二つが足りなかった。

* Fireworks は、tool を呼びながら考えるモデルに、それまでの応答の `reasoning_content` を返すことを求める ([Reasoning](https://docs.fireworks.ai/guides/reasoning) に "you MUST include")。ADR 14 は、Chat Completions には thinking を送る場所が無いとして、受け取った推論を履歴に残していなかった。モデルは tool の結果を受け取るたびに、それまでの推論を失う。
* Fireworks は、会話ごとの ID を `x-session-affinity` で受け取ると、同じ会話の request を同じプロンプトキャッシュに送る ([Prompt caching](https://docs.fireworks.ai/guides/prompt-caching))。socium は送っていなかった。

Chat Completions の仕様そのものには `reasoning_content` が無く、受け付けない送り先もありうる。どの送り先に返すかを決める。

## Decision Drivers

* Fireworks のモデルが、tool 呼び出しをまたいで推論を続けられる。
* `reasoning_content` を受け付けると分かっていない送り先には送らない。
* thinking は、それを書いたモデルにだけ返す (ADR 14)。

## Considered Options

* モデルの feature `reasoning_content` で名指す
* Chat Completions のすべての送り先に返す
* Fireworks の Anthropic 互換の口につなぐ

## Decision Outcome

Chosen option: 「モデルの feature `reasoning_content` で名指す」。

* `reasoning_content` は `openai-chat` のモデルだけが持てる。ほかの wire のモデルに書くと、registry が誤りにする。
* この feature を持つモデルの推論は thinking のブロックとして履歴に残し、同じ provider の同じモデルへの request で、assistant の message の `reasoning_content` として返す。feature の無いモデルの推論は、今までどおり Activity 欄に出すだけで残さない。
* Chat Completions の推論には署名が無い。ブロックの署名には固定の印 `reasoning_content` を入れ、ほかの wire の thinking と、署名が届く前に切れた thinking (ADR 38) から区別する。
* `socium models import fireworks-ai` は、推論するモデルのすべてに `reasoning_content` を付け、provider に `session_header = "x-session-affinity"` を書き出す。Fireworks は、対応しないモデルは余分な推論を無視すると書いているので、モデルごとには分けない。
* 過去のどの推論を prompt に入れるかは、モデルごとの既定に任せ、`reasoning_history` は送らない。

### Consequences

* Good, because Fireworks のモデルが、tool の結果を受け取った後も、それまでの推論を読める。
* Good, because feature を書いていない送り先への request は変わらない。
* Bad, because 履歴と request が推論の分だけ大きくなる。
* Bad, because ほかの provider のモデルに要るときは、利用者が `models.toml` に feature を書く必要がある。

### Confirmation

単体テストで次を確かめる。

* 流れてきた推論が、次の request の `reasoning_content` に同じ文字列で入る。ほかの wire の thinking は入らず、feature が無ければ何も入らない。
* 同じ provider の同じモデルが書いた推論だけを読む。
* registry が、`openai-chat` でないモデルの `reasoning_content` を拒む。
* `fireworks-ai` の取り込みで feature とヘッダーが書かれ、`opencode` の取り込みには feature が書かれない。

Fireworks の実際の応答は、キーを使って `SOCIUM_LIVE_MODEL` の live テストで確かめる。

## Pros and Cons of the Options

### feature `reasoning_content`

* Good, because 受け付けると分かっている送り先にだけ送る。
* Bad, because registry の feature が一つ増える。

### すべての送り先に返す

* Good, because 設定が要らない。
* Bad, because 知らない項目を拒む送り先で、request が失敗しうる。

### Anthropic 互換の口

* Good, because 今の `anthropic` の wire が thinking を返せる。
* Bad, because models.dev のカタログは Chat Completions の口を載せているので、取り込みで接続先を書き換えることになる。

## More Information

仕様は 2026-12-26 に Fireworks の文書で確かめた。会話ごとの ID は [ADR 34](0034-会話ごとの乱数のidをproviderが名指すヘッダーで送りopencode-goにつなぐ.md) のものを使う。
