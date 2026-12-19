# Heading one with `code` and a [link](https://example.com)

A paragraph with **bold**, *italic*, ***both***, ~~struck~~, `inline code`, a
[link to a page](https://example.com), a bare URL https://example.com/path and
an emoji :rocket:. The sentence goes on for long enough that it wraps onto a
second line in the content column, which shows the line height.

A second paragraph with a footnote[^1], a key <kbd>Ctrl</kbd>+<kbd>C</kbd> and
H<sub>2</sub>O.

## Heading two

Text under heading two.

### Heading three

Text under heading three.

#### Heading four

Text under heading four.

##### Heading five

###### Heading six

## Lists

- First item
- Second item with `code`
  - Nested item
    - Third level
      - Fourth level
  - Another nested item
- Third item

1. Number one
2. Number two
   1. Nested number
   2. Another one
3. Number three

A loose list:

- First loose item

- Second loose item

  with a second paragraph

- [x] Finished task
- [ ] Open task

## Quotes and alerts

> A quote with **bold** text and `code`.
>
> > A nested quote.

> [!NOTE]
> Useful information that users should know.

> [!TIP]
> Helpful advice for doing things better.

> [!IMPORTANT]
> Key information users need to know.

> [!WARNING]
> Urgent info that needs attention.

> [!CAUTION]
> Advises about risks of certain actions.

## Code

```rust
/// Adds two numbers.
#[derive(Debug, Clone)]
pub struct Point<T> { x: T, y: T }

impl Point<f64> {
    pub fn norm(&self) -> f64 {
        let sum = self.x * self.x + self.y * self.y; // squared
        println!("sum = {}", sum);
        sum.sqrt()
    }
}
const LIMIT: usize = 42;
```

```python
import os
from typing import Optional

class Greeter(Base):
    """Says hello."""

    @property
    def name(self) -> Optional[str]:
        # a comment
        return os.environ.get("NAME", None)

for i in range(10):
    print(f"hello {i}", end="\n")
```

```sh
# install it
export PATH="$HOME/bin:$PATH"
curl -fsSL https://example.com/install.sh | bash
if [ -f foo ]; then echo "found $foo"; fi
```

```json
{ "name": "shw", "version": 1.5, "ok": true, "none": null }
```

```toml
[package]
name = "shw" # the name
version = 3
```

```yaml
on:
  push: true
  branches: [main]
name: "CI" # comment
```

```typescript
interface User { id: number; name?: string }
export const find = async (id: number): Promise<User> => {
  return await fetch(`/users/${id}`).then((r) => r.json());
};
```

```js
const express = require("express");
function add(a, b) { return a + b; }
class Foo extends Bar { constructor() { super(); this.x = 1; } }
```

```diff
@@ -1,2 +1,2 @@
-removed line
+added line
 context
```

```dockerfile
FROM rust:1-alpine
RUN apk add --no-cache musl-dev
```

```cpp
#include <vector>
int main(int argc, char** argv) {
  std::vector<int> v{1, 2, 3};
  return v.size() > 2 ? 0 : 1; // done
}
```

```html
<div class="box" id="a">text</div>
```

```
plain block without a language
```

## Tables

| Left | Center | Right |
|:-----|:------:|------:|
| one | two | 3 |
| `code` | **bold** | 1234 |
| [link](https://example.com) | a longer cell | 5 |
| last | row | 6 |

| Option | Description |
|---|---|
| `--width` | Sets the width of the output in cells. The text of this cell is long enough that it has to wrap onto another line of the table. |
| `--height` | Sets the height. |

---

<details>
<summary>Summary text</summary>

Hidden details.

</details>

Last paragraph.

[^1]: The footnote text.
