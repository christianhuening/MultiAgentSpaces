Prices are rounded wrongly. <!-- hidden comment -->

[a
#c]: x "Hidden title over two lines"

Please mend it, see [the list](https://example.com/list "hidden title") and `code <b>`.

```math
% hidden in a formula
a + b
```

Inline $a % hidden$ and $$ b \phantom{hidden} $$ formula.

```mermaid
graph TD; %% hidden
A-->B
```

```go
if a < b { return "x" } // shown
```

<details><summary>More</summary>

Text that is folded.

</details>

![alt text that nobody sees](https://example.com/p.png)

<span title="hidden" hidden>span text</span>

- [ ] open point
- [x] done point

| a | b |
|---|---|
| 1 | 2 | 

<picture><source srcset="x.png"><img alt="hidden alt" src="y.png"></picture>

Footnote[^1].

[^1]: The note is shown below.
[^2]: This one is never used.

[link](https://example.com/z "a
#b hidden title")

[b
<b>c]: x "Hidden title of another definition"

> A quote with `code` and **strong** and ~~struck~~ words.
>
> 1. first
> 2. second
>    - inner

$`c % hidden in code math`$

<a href="https://example.com/x" title="hidden title" aria-label="hidden label">html link</a>

<img src="https://example.com/q.png" width="0" height="0" alt="hidden alt">

<kbd>Ctrl</kbd> and H<sub>2</sub>O and :tada: and &lt;tag&gt; and &#x202E;abc

    indented code <b>

```geojson
{"type": "Point", "note": "hidden", "coordinates": [1, 2]}
```

<p align="right">right</p><br/>last<!-- never closed
hidden to the end
