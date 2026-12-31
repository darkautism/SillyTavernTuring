# SillyTavernTuring

一張酒館卡裡常混著好幾種程式：世界書觸發規則、巨集、EJS 模板、MVU 更新、正則、腳本。它們共用狀態，卻各跑各的，合起來是一台沒人畫過的狀態機。

這個工具把它們放進同一棵樹，在「狀態未知」的情況下跑一遍並化簡，再讀出剩下的東西。**它不執行卡片，也不需要酒館。**

## 輸出

輸入一張卡或世界書（JSON／PNG），輸出四項：

| | 內容 |
|---|---|
| `data` | 永遠不變的文字 |
| `state` | 會被讀寫的變數，包含宿主暗中保存的計時（黏性、冷卻） |
| `rules` | 什麼條件下，顯示哪段文字或改哪個變數。由模型決定的改動標為 `model-writes` |
| `residue` | 看不懂的部分、位置與原因 |

另有 `eliminated`（證明不會有作用而移除的部分與理由）和 `ledger`。

`ledger` 逐位元組記帳：讀進來的文字一定等於 `data + state + rules + residue + eliminated`，對不上就會中止。所以看不懂的東西不會默默消失，殘渣為 0 才有意義。

```jsonc
// <% if (getvar('trust') >= 30) { %>他說了實話。<% } %>
{ "when": [">=", ["var", "trust"], 30], "do": { "show": "d1" } }
```

條件寫成 JSON 的 S-expression。同一段文字裡，所有條件讀的都是這段文字執行前的狀態。

## 化簡到哪裡

- **一段文字之內**：區域變數代換掉，分支攤平成條件，重複或被其他條件涵蓋的比較刪除，互相矛盾的整條移除。
- **整張卡**：每個變數列出誰讀、誰寫。讀一個分支等於讀它底下所有的值。
- **還沒做**：跨條目的化簡。例如 A 條目寫入的值還不會代進 B 條目的條件，也還沒把變數與規則還原成「階段 → 階段」的狀態機。

## 使用

```bash
cargo run --release -- card.png            # 輸出四項
cargo run --release -- check cards/        # 統計殘渣；全部為 0 才成功
```

## 完成的定義

`check` 對指定的一批卡回報殘渣為 0。目前還沒到。

常用插件的操作都列在 [`tests/ops.tsv`](tests/ops.tsv)，清單取自酒館、ST-Prompt-Template、MagVarUpdate、JS-Slash-Runner 的原始碼。有測資的必須零殘渣，沒測資的就是缺口：

| 來源 | 已支援 | 全部 |
|---|---|---|
| ejs-function | 67 | 73 |
| ejs-syntax | 22 | 37 |
| entry-mark | 15 | 15 |
| entry-setting | 29 | 43 |
| helper-function | 0 | 165 |
| helper-macro | 15 | 15 |
| js-library | 33 | 39 |
| lodash | 11 | 31 |
| macro | 96 | 96 |
| macro-shorthand | 17 | 17 |
| mvu-update | 14 | 16 |
| slash-command | 0 | 297 |

「已支援」表示能抽成規則而不留殘渣。EJS 的結果另外由 `tests/oracle.rs` 驗證：同一段模板用真的 JavaScript 引擎和抽出的規則各跑一次，比對輸出與狀態。巨集與 MVU 還沒有這種對照。

真實卡片不放進這個 repo。要在本機用自己的卡驗證：

```bash
STT_CORPUS=/path/to/cards cargo test --test oracle -- --nocapture
```

## 已知限制

- 聊天變數與訊息變數視為同一個空間，全域變數分開。
- EJS 標籤的空白修剪（`<%_`、`-%>`）沒有還原。
- 迴圈只展開內容固定的清單；走訪遊玩中才知道的清單會留下殘渣。
- 腳本（JavaScript）、帶程式的頁面、斜線指令全部列為殘渣。
- 酒館不認得的巨集會原樣留在文字裡，這裡先列為殘渣，因為腳本可能註冊了它。
