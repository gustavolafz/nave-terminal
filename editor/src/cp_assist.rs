use crate::rope::Rope;
use crate::syntax::Language;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

// =============================================================================
// 1. Smart Identifier, STL & Snippet Autocomplete Engine (<0.2ms, zero LSP)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    DeclaredVar,
    Identifier,
    Stl,
    Snippet,
}

impl CompletionKind {
    pub fn tag(self) -> &'static str {
        match self {
            CompletionKind::DeclaredVar => "var",
            CompletionKind::Identifier => "id",
            CompletionKind::Stl => "stl",
            CompletionKind::Snippet => "snip",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompletionItem {
    pub label: String,
    pub insert: String,
    pub detail: String,
    pub kind: CompletionKind,
    pub score: i32,
}

#[derive(Clone, Debug)]
pub struct CompletionPopup {
    pub prefix: String,
    pub start_byte: usize,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
    pub user_navigated: bool,
    pub forced: bool,
}

impl CompletionPopup {
    pub fn active(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }

    pub fn ghost_suffix(&self) -> Option<&str> {
        let item = self.active()?;
        if item.kind == CompletionKind::Snippet {
            return None;
        }
        item.label.strip_prefix(&self.prefix).filter(|s| !s.is_empty())
    }

    pub fn move_sel(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(n)) as usize;
        self.user_navigated = true;
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Computes ranked completions at `cursor_byte` in `rope`.
/// - When `forced == false`: requires prefix >= 2 chars, candidate >= `min_ident_len` (default 4),
///   and candidate saves at least 2 extra chars (`cand.len() >= prefix.len() + 2`), EXCEPT exact
///   member-access (`.`, `->`, `::`) or exact snippet trigger when `!exam_mode`.
/// - When `forced == true` (`Ctrl+Space`): triggers from prefix >= 1 char (or after `.`/`->`/`::`).
pub fn compute_completions(
    rope: &Rope,
    cursor_byte: usize,
    lang: Language,
    min_ident_len: usize,
    exam_mode: bool,
    forced: bool,
) -> Option<CompletionPopup> {
    let (row, col) = rope.byte_to_line_col(cursor_byte);
    let line = rope.line(row);
    let line_start = rope.line_start_byte(row);

    // Byte offset inside `line`
    let col_byte = line
        .char_indices()
        .nth(col)
        .map(|(b, _)| b)
        .unwrap_or(line.len());

    // Do not auto-trigger in the middle of an identifier
    if !forced && col_byte < line.len() && is_ident_byte(line.as_bytes()[col_byte]) {
        return None;
    }

    let before = &line[..col_byte];
    // Skip inside obvious line comments
    let trimmed_before = before.trim_start();
    if trimmed_before.starts_with("//") || (lang == Language::Python && trimmed_before.starts_with('#')) {
        return None;
    }

    // Extract identifier prefix immediately before cursor
    let bytes = before.as_bytes();
    let mut pref_start = bytes.len();
    while pref_start > 0 && is_ident_byte(bytes[pref_start - 1]) {
        pref_start -= 1;
    }
    let prefix = &before[pref_start..];
    if !prefix.is_empty() && !is_ident_start(prefix.as_bytes()[0]) {
        return None;
    }

    let after_member = before[..pref_start].ends_with('.')
        || before[..pref_start].ends_with("->")
        || before[..pref_start].ends_with("::");

    if !forced {
        if after_member {
            if prefix.len() < 2 {
                return None;
            }
        } else if prefix.len() < 2 {
            return None;
        }
    } else if prefix.is_empty() && !after_member {
        return None;
    }

    let eff_min_len = if forced { 2 } else { min_ident_len.max(3) };
    let start_byte = line_start + pref_start;
    let pref_lower = prefix.to_ascii_lowercase();

    let mut best_map: HashMap<String, CompletionItem> = HashMap::new();
    let mut insert_cand = |item: CompletionItem| {
        if let Some(existing) = best_map.get_mut(&item.label) {
            if item.score > existing.score {
                *existing = item;
            }
        } else {
            best_map.insert(item.label.clone(), item);
        }
    };

    // 1. Scan document identifiers & declarations (capped to 4000 lines around cursor for <0.2ms speed)
    if !after_member {
        let total_lines = rope.line_count();
        let scan_start = row.saturating_sub(2000);
        let scan_end = (row + 2000).min(total_lines);

        let mut freq: HashMap<String, (usize, usize, bool)> = HashMap::new(); // (count, closest_dist, is_decl)
        for r in scan_start..scan_end {
            let ltxt = rope.line(r);
            let lbytes = ltxt.as_bytes();
            let dist = r.abs_diff(row);
            let is_above = r <= row;
            let trimmed = ltxt.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                continue;
            }

            let mut i = 0usize;
            let mut prev_word = "";
            let mut in_str: Option<u8> = None;
            while i < lbytes.len() {
                let b = lbytes[i];
                if let Some(q) = in_str {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == q {
                        in_str = None;
                    }
                    i += 1;
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    in_str = Some(b);
                    i += 1;
                    continue;
                }
                if b == b'/' && i + 1 < lbytes.len() && lbytes[i + 1] == b'/' {
                    break;
                }
                if lang == Language::Python && b == b'#' {
                    break;
                }

                if is_ident_start(b) {
                    let s = i;
                    while i < lbytes.len() && is_ident_byte(lbytes[i]) {
                        i += 1;
                    }
                    // Skip the exact token currently being typed at the cursor
                    if r == row && s == pref_start && i == col_byte {
                        continue;
                    }
                    let word = &ltxt[s..i];
                    if word.len() < eff_min_len || word == prefix {
                        prev_word = word;
                        continue;
                    }
                    if !forced && word.len() < prefix.len() + 2 {
                        prev_word = word;
                        continue;
                    }
                    let exact_pref = word.starts_with(prefix);
                    let ci_pref = exact_pref || word.to_ascii_lowercase().starts_with(&pref_lower);
                    if !ci_pref {
                        prev_word = word;
                        continue;
                    }

                    // Detect if this looks like a variable/type/fn/macro declaration
                    let mut rest_after = &ltxt[i..];
                    rest_after = rest_after.trim_start();
                    let is_decl = is_decl_lead(prev_word, lang)
                        || (lang == Language::Python && rest_after.starts_with('=') && !rest_after.starts_with("=="))
                        || (matches!(lang, Language::CLike | Language::Rust | Language::Java | Language::Go)
                            && (rest_after.starts_with('=')
                                || rest_after.starts_with('(')
                                || rest_after.starts_with(';')
                                || rest_after.starts_with('[')
                                || rest_after.starts_with(','))
                            && !prev_word.is_empty()
                            && is_type_like(prev_word));

                    let entry = freq.entry(word.to_string()).or_insert((0, dist, false));
                    entry.0 += 1;
                    if dist < entry.1 || (is_above && dist <= entry.1 + 5) {
                        entry.1 = dist;
                    }
                    if is_decl {
                        entry.2 = true;
                    }
                    prev_word = word;
                } else {
                    if !b.is_ascii_whitespace() && !matches!(b, b'&' | b'*' | b'>' | b',') {
                        prev_word = "";
                    }
                    i += 1;
                }
            }
        }

        for (word, (count, dist, is_decl)) in freq {
            let exact_case = word.starts_with(prefix);
            let mut score = if is_decl { 320 } else { 180 };
            if exact_case {
                score += 60;
            }
            score += (50i32 - (dist as i32).min(50)) * 2;
            score += (count as i32).min(15) * 4;
            score -= (word.len() as i32) / 3;
            insert_cand(CompletionItem {
                label: word.clone(),
                insert: word,
                detail: if is_decl { "declarada".into() } else { "buffer".into() },
                kind: if is_decl {
                    CompletionKind::DeclaredVar
                } else {
                    CompletionKind::Identifier
                },
                score,
            });
        }
    }

    // 2. Curated STL / Language Builtins & Member Methods (zero-latency CP dictionary)
    let dict: &[(&str, &str)] = if after_member {
        match lang {
            Language::CLike => CPP_MEMBER_STL,
            Language::Python => PY_MEMBER_STL,
            Language::Rust => RUST_MEMBER_STL,
            _ => &[],
        }
    } else {
        match lang {
            Language::CLike => CPP_CP_STL,
            Language::Python => PY_CP_STL,
            Language::Rust => RUST_CP_STL,
            _ => &[],
        }
    };

    let dict_len = dict.len();
    for (idx, &(sym, desc)) in dict.iter().enumerate() {
        if sym == prefix {
            continue;
        }
        if !after_member && sym.len() < eff_min_len {
            continue;
        }
        if !forced && !after_member && sym.len() < prefix.len() + 2 {
            continue;
        }
        if !prefix.is_empty() && !sym.to_ascii_lowercase().starts_with(&pref_lower) {
            continue;
        }
        let exact = sym.starts_with(prefix);
        let prio = ((dict_len - idx) * 35 / dict_len.max(1)) as i32;
        let score = if after_member { 260 } else { 110 } + if exact { 40 } else { 0 } + prio;
        insert_cand(CompletionItem {
            label: sym.to_string(),
            insert: sym.to_string(),
            detail: desc.to_string(),
            kind: CompletionKind::Stl,
            score,
        });
    }

    // 3. Offline CP Snippets (disabled automatically in Exam Mode!)
    if !exam_mode && !after_member && !prefix.is_empty() {
        for snip in all_snippets(lang) {
            if snip.trigger.starts_with(prefix) {
                let exact = snip.trigger == prefix;
                if exact || forced || snip.trigger.len() >= prefix.len() + 1 {
                    insert_cand(CompletionItem {
                        label: format!("{} ▸", snip.trigger),
                        insert: snip.body,
                        detail: snip.description,
                        kind: CompletionKind::Snippet,
                        score: if exact { 420 } else { 140 },
                    });
                }
            }
        }
    }

    let mut items: Vec<CompletionItem> = best_map.into_values().collect();
    if items.is_empty() {
        return None;
    }
    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    items.truncate(8);

    Some(CompletionPopup {
        prefix: prefix.to_string(),
        start_byte,
        items,
        selected: 0,
        user_navigated: false,
        forced,
    })
}

fn is_decl_lead(word: &str, lang: Language) -> bool {
    match lang {
        Language::CLike => matches!(
            word,
            "int" | "long" | "ll" | "ull" | "i64" | "u64" | "double" | "ld" | "float" | "bool"
                | "char" | "auto" | "string" | "str" | "size_t" | "uint32_t" | "uint64_t"
                | "int64_t" | "int32_t" | "void" | "const" | "constexpr" | "static" | "struct"
                | "class" | "enum" | "using" | "typedef" | "define" | "vi" | "vll" | "pii" | "pll"
                | "vector" | "pair" | "map" | "set" | "unordered_map" | "unordered_set"
                | "priority_queue" | "queue" | "stack" | "deque" | "array" | "bitset"
        ),
        Language::Python => matches!(word, "def" | "class" | "for" | "as" | "import" | "global" | "nonlocal"),
        Language::Rust => matches!(word, "let" | "mut" | "const" | "static" | "fn" | "struct" | "enum" | "type" | "for"),
        Language::JsTs => matches!(word, "const" | "let" | "var" | "function" | "class" | "type" | "interface"),
        Language::Go => matches!(word, "var" | "const" | "func" | "type"),
        Language::Java => matches!(word, "int" | "long" | "double" | "boolean" | "char" | "String" | "var" | "final" | "class"),
        _ => false,
    }
}

fn is_type_like(word: &str) -> bool {
    word.as_bytes().first().is_some_and(|b| b.is_ascii_uppercase())
        || matches!(
            word,
            "int" | "long" | "ll" | "ull" | "double" | "ld" | "float" | "bool" | "char"
                | "auto" | "string" | "vi" | "vll" | "pii" | "pll" | "usize" | "isize"
                | "i32" | "i64" | "u32" | "u64" | "f64"
        )
}

const CPP_CP_STL: &[(&str, &str)] = &[
    ("vector", "STL"),
    ("priority_queue", "STL heap"),
    ("unordered_map", "STL hash"),
    ("unordered_set", "STL hash"),
    ("multiset", "STL"),
    ("multimap", "STL"),
    ("deque", "STL"),
    ("queue", "STL"),
    ("stack", "STL"),
    ("bitset", "STL"),
    ("pair", "STL"),
    ("tuple", "STL"),
    ("string", "STL"),
    ("lower_bound", "algo"),
    ("upper_bound", "algo"),
    ("binary_search", "algo"),
    ("next_permutation", "algo"),
    ("prev_permutation", "algo"),
    ("reverse", "algo"),
    ("unique", "algo"),
    ("accumulate", "algo"),
    ("partial_sum", "algo"),
    ("iota", "algo"),
    ("nth_element", "algo"),
    ("stable_sort", "algo"),
    ("min_element", "algo"),
    ("max_element", "algo"),
    ("make_pair", "STL"),
    ("make_tuple", "STL"),
    ("to_string", "STL"),
    ("stoll", "STL"),
    ("getline", "IO"),
    ("fixed", "IO"),
    ("setprecision", "IO"),
    ("INT_MAX", "const"),
    ("INT_MIN", "const"),
    ("LLONG_MAX", "const"),
    ("LLONG_MIN", "const"),
    ("__builtin_popcount", "bit"),
    ("__builtin_popcountll", "bit"),
    ("__builtin_clzll", "bit"),
    ("__builtin_ctzll", "bit"),
    ("__gcd", "math"),
    ("numeric_limits", "STL"),
];

const CPP_MEMBER_STL: &[(&str, &str)] = &[
    ("push_back", "vec"),
    ("emplace_back", "vec"),
    ("pop_back", "vec"),
    ("begin", "iter"),
    ("end", "iter"),
    ("rbegin", "iter"),
    ("rend", "iter"),
    ("size", "len"),
    ("empty", "bool"),
    ("clear", "mut"),
    ("resize", "mut"),
    ("reserve", "cap"),
    ("assign", "mut"),
    ("front", "elem"),
    ("back", "elem"),
    ("push", "pq/q"),
    ("emplace", "pq/set"),
    ("pop", "pq/q"),
    ("top", "pq/stk"),
    ("insert", "set/map"),
    ("erase", "mut"),
    ("find", "lookup"),
    ("count", "lookup"),
    ("contains", "C++20"),
    ("lower_bound", "ordered"),
    ("upper_bound", "ordered"),
    ("substr", "string"),
    ("first", "pair"),
    ("second", "pair"),
    ("push_front", "deque"),
    ("pop_front", "deque"),
];

const PY_CP_STL: &[(&str, &str)] = &[
    ("defaultdict", "collections"),
    ("Counter", "collections"),
    ("deque", "collections"),
    ("bisect_left", "bisect"),
    ("bisect_right", "bisect"),
    ("heappush", "heapq"),
    ("heappop", "heapq"),
    ("heapify", "heapq"),
    ("lru_cache", "functools"),
    ("cache", "functools"),
    ("accumulate", "itertools"),
    ("combinations", "itertools"),
    ("permutations", "itertools"),
    ("enumerate", "builtin"),
    ("sorted", "builtin"),
    ("reversed", "builtin"),
    ("readline", "sys.stdin"),
    ("setrecursionlimit", "sys"),
    ("math.gcd", "math"),
    ("math.lcm", "math"),
    ("math.isqrt", "math"),
    ("math.comb", "math"),
    ("float('inf')", "const"),
];

const PY_MEMBER_STL: &[(&str, &str)] = &[
    ("append", "list"),
    ("appendleft", "deque"),
    ("popleft", "deque"),
    ("extend", "list"),
    ("insert", "list"),
    ("remove", "list"),
    ("reverse", "list"),
    ("sort", "list"),
    ("index", "seq"),
    ("count", "seq"),
    ("split", "str"),
    ("strip", "str"),
    ("join", "str"),
    ("startswith", "str"),
    ("endswith", "str"),
    ("items", "dict"),
    ("keys", "dict"),
    ("values", "dict"),
    ("setdefault", "dict"),
    ("update", "dict/set"),
    ("discard", "set"),
];

const RUST_CP_STL: &[(&str, &str)] = &[
    ("VecDeque", "std"),
    ("BinaryHeap", "std"),
    ("HashMap", "std"),
    ("HashSet", "std"),
    ("BTreeMap", "std"),
    ("BTreeSet", "std"),
    ("Reverse", "std::cmp"),
    ("println!", "macro"),
    ("eprintln!", "macro"),
    ("format!", "macro"),
    ("vec!", "macro"),
];

const RUST_MEMBER_STL: &[(&str, &str)] = &[
    ("push", "vec"),
    ("pop", "vec"),
    ("push_back", "deque"),
    ("pop_front", "deque"),
    ("iter", "iter"),
    ("into_iter", "iter"),
    ("enumerate", "iter"),
    ("collect", "iter"),
    ("unwrap_or", "opt"),
    ("unwrap_or_default", "opt"),
    ("entry", "map"),
    ("or_insert", "map"),
    ("binary_search", "slice"),
    ("partition_point", "slice"),
    ("sort_unstable", "slice"),
    ("windows", "slice"),
];

// =============================================================================
// 2. Offline CP Snippets Library (Built-ins + ~/.config/nave/snippets/*)
// =============================================================================

#[derive(Clone, Debug)]
pub struct Snippet {
    pub trigger: String,
    pub description: String,
    pub body: String,
}

pub fn snippets_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".config")
        })
        .join("nave/snippets")
}

pub fn all_snippets(lang: Language) -> Vec<Snippet> {
    let mut map: HashMap<String, Snippet> = HashMap::new();

    if lang == Language::Python {
        for &(trig, desc, body) in PY_SNIPPETS {
            map.insert(
                trig.to_string(),
                Snippet {
                    trigger: trig.to_string(),
                    description: desc.to_string(),
                    body: body.to_string(),
                },
            );
        }
    } else {
        for &(trig, desc, body) in CPP_SNIPPETS {
            map.insert(
                trig.to_string(),
                Snippet {
                    trigger: trig.to_string(),
                    description: desc.to_string(),
                    body: body.to_string(),
                },
            );
        }
    }

    // Load custom user snippets from ~/.config/nave/snippets/<trigger>.{txt,cpp,py}
    let dir = snippets_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            let matches_lang = match ext {
                "py" => lang == Language::Python,
                "cpp" | "cc" | "h" => lang == Language::CLike,
                "txt" | "snip" | "" => true,
                _ => false,
            };
            if !matches_lang {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
            if let Ok(body) = fs::read_to_string(&p) {
                if !body.is_empty() {
                    map.insert(
                        stem.to_string(),
                        Snippet {
                            trigger: stem.to_string(),
                            description: "custom snippet".to_string(),
                            body: body.trim_end_matches('\n').to_string(),
                        },
                    );
                }
            }
        }
    }

    let mut out: Vec<Snippet> = map.into_values().collect();
    out.sort_by(|a, b| a.trigger.cmp(&b.trigger));
    out
}

pub fn find_snippet(trigger: &str, lang: Language) -> Option<Snippet> {
    all_snippets(lang).into_iter().find(|s| s.trigger == trigger)
}

const CPP_SNIPPETS: &[(&str, &str, &str)] = &[
    (
        "cp",
        "Template Codeforces (multi-test + fast IO)",
        "#include <bits/stdc++.h>\nusing namespace std;\n\nusing ll = long long;\nusing pii = pair<int, int>;\nusing pll = pair<ll, ll>;\nusing vi = vector<int>;\nusing vll = vector<ll>;\n\n#define all(x) (x).begin(), (x).end()\n#define sz(x) (int)(x).size()\n\n#ifdef LOCAL\n#define dbg(x) cerr << \"[\" << #x << \" = \" << (x) << \"]\\n\"\n#else\n#define dbg(x)\n#endif\n\nvoid solve() {\n    int n;\n    cin >> n;\n    \n}\n\nint main() {\n    ios::sync_with_stdio(false);\n    cin.tie(nullptr);\n    int t = 1;\n    cin >> t;\n    while (t--) solve();\n    return 0;\n}",
    ),
    (
        "cp1",
        "Template ICPC / single-test (fast IO)",
        "#include <bits/stdc++.h>\nusing namespace std;\n\nusing ll = long long;\nusing vi = vector<int>;\nusing vll = vector<ll>;\n#define all(x) (x).begin(), (x).end()\n\nint main() {\n    ios::sync_with_stdio(false);\n    cin.tie(nullptr);\n    int n;\n    if (!(cin >> n)) return 0;\n    \n    return 0;\n}",
    ),
    (
        "dsu",
        "Disjoint Set Union (path compression + size)",
        "struct DSU {\n    vector<int> p, sz;\n    DSU(int n) : p(n), sz(n, 1) { iota(p.begin(), p.end(), 0); }\n    int find(int x) { return p[x] == x ? x : p[x] = find(p[x]); }\n    bool unite(int a, int b) {\n        a = find(a); b = find(b);\n        if (a == b) return false;\n        if (sz[a] < sz[b]) swap(a, b);\n        p[b] = a; sz[a] += sz[b];\n        return true;\n    }\n};",
    ),
    (
        "segtree",
        "Segment Tree iterativa (point update + range sum)",
        "struct SegTree {\n    int n;\n    vector<long long> t;\n    SegTree(int n) : n(n), t(2 * n, 0) {}\n    void update(int p, long long v) {\n        for (t[p += n] = v; p > 1; p >>= 1) t[p >> 1] = t[p] + t[p ^ 1];\n    }\n    long long query(int l, int r) { // [l, r]\n        long long res = 0;\n        for (l += n, r += n + 1; l < r; l >>= 1, r >>= 1) {\n            if (l & 1) res += t[l++];\n            if (r & 1) res += t[--r];\n        }\n        return res;\n    }\n};",
    ),
    (
        "bit",
        "Fenwick Tree / BIT (1-indexed)",
        "struct BIT {\n    int n;\n    vector<long long> bit;\n    BIT(int n) : n(n), bit(n + 1, 0) {}\n    void add(int i, long long delta) {\n        for (; i <= n; i += i & -i) bit[i] += delta;\n    }\n    long long sum(int i) {\n        long long s = 0;\n        for (; i > 0; i -= i & -i) s += bit[i];\n        return s;\n    }\n    long long query(int l, int r) { return sum(r) - sum(l - 1); }\n};",
    ),
    (
        "dijk",
        "Dijkstra shortest path (min-heap)",
        "const long long INF = 4e18;\nvector<long long> dist(n, INF);\npriority_queue<pair<long long, int>, vector<pair<long long, int>>, greater<>> pq;\ndist[src] = 0;\npq.push({0, src});\nwhile (!pq.empty()) {\n    auto [d, u] = pq.top(); pq.pop();\n    if (d != dist[u]) continue;\n    for (auto [v, w] : adj[u]) {\n        if (d + w < dist[v]) {\n            dist[v] = d + w;\n            pq.push({dist[v], v});\n        }\n    }\n}",
    ),
    (
        "bfs",
        "BFS grafo / distancias",
        "vector<int> dist(n, -1);\nqueue<int> q;\ndist[src] = 0;\nq.push(src);\nwhile (!q.empty()) {\n    int u = q.front(); q.pop();\n    for (int v : adj[u]) {\n        if (dist[v] == -1) {\n            dist[v] = dist[u] + 1;\n            q.push(v);\n        }\n    }\n}",
    ),
    (
        "dfs",
        "DFS recursivo com lambda",
        "vector<bool> vis(n, false);\nauto dfs = [&](auto&& self, int u, int p) -> void {\n    vis[u] = true;\n    for (int v : adj[u]) {\n        if (v == p || vis[v]) continue;\n        self(self, v, u);\n    }\n};\ndfs(dfs, 0, -1);",
    ),
    (
        "lca",
        "Binary Lifting LCA",
        "const int LOG = 20;\nvector<vector<int>> up(LOG, vector<int>(n));\nvector<int> depth(n, 0);\nauto dfs_lca = [&](auto&& self, int u, int p) -> void {\n    up[0][u] = p;\n    for (int k = 1; k < LOG; k++) up[k][u] = up[k - 1][up[k - 1][u]];\n    for (int v : adj[u]) if (v != p) {\n        depth[v] = depth[u] + 1;\n        self(self, v, u);\n    }\n};\nauto lca = [&](int u, int v) -> int {\n    if (depth[u] < depth[v]) swap(u, v);\n    int diff = depth[u] - depth[v];\n    for (int k = 0; k < LOG; k++) if ((diff >> k) & 1) u = up[k][u];\n    if (u == v) return u;\n    for (int k = LOG - 1; k >= 0; k--) if (up[k][u] != up[k][v]) { u = up[k][u]; v = up[k][v]; }\n    return up[0][u];\n};",
    ),
    (
        "kmp",
        "Prefix function (KMP)",
        "vector<int> prefix_function(const string& s) {\n    int n = (int)s.size();\n    vector<int> pi(n, 0);\n    for (int i = 1; i < n; i++) {\n        int j = pi[i - 1];\n        while (j > 0 && s[i] != s[j]) j = pi[j - 1];\n        if (s[i] == s[j]) j++;\n        pi[i] = j;\n    }\n    return pi;\n}",
    ),
    (
        "modpow",
        "Exponenciacao modular rapida",
        "const long long MOD = 1e9 + 7;\nlong long modpow(long long a, long long e, long long m = MOD) {\n    long long res = 1;\n    a %= m;\n    while (e > 0) {\n        if (e & 1) res = (__int128)res * a % m;\n        a = (__int128)a * a % m;\n        e >>= 1;\n    }\n    return res;\n}",
    ),
    (
        "sieve",
        "Crivo de Eratostenes",
        "vector<bool> is_prime(MAXN + 1, true);\nis_prime[0] = is_prime[1] = false;\nfor (int i = 2; 1LL * i * i <= MAXN; i++) {\n    if (is_prime[i]) {\n        for (int j = i * i; j <= MAXN; j += i) is_prime[j] = false;\n    }\n}",
    ),
    (
        "dbg",
        "Macro de debug LOCAL para containers",
        "#ifdef LOCAL\ntemplate <typename T> void _dbg(const T& x) { cerr << x; }\ntemplate <typename A, typename B> void _dbg(const pair<A, B>& p) { cerr << '('; _dbg(p.first); cerr << ','; _dbg(p.second); cerr << ')'; }\ntemplate <typename T> void _dbg(const vector<T>& v) { cerr << '['; for (size_t i = 0; i < v.size(); i++) { if (i) cerr << ','; _dbg(v[i]); } cerr << ']'; }\n#define dbg(x) do { cerr << #x << \" = \"; _dbg(x); cerr << '\\n'; } while (0)\n#else\n#define dbg(x)\n#endif",
    ),
];

const PY_SNIPPETS: &[(&str, &str, &str)] = &[
    (
        "cp",
        "Template Python CP (fast stdin)",
        "import sys\ninput = sys.stdin.readline\n\ndef solve():\n    n = int(input())\n    \n\ndef main():\n    t = int(input())\n    for _ in range(t):\n        solve()\n\nif __name__ == '__main__':\n    main()",
    ),
    (
        "dsu",
        "Disjoint Set Union (Python)",
        "class DSU:\n    def __init__(self, n):\n        self.p = list(range(n))\n        self.sz = [1] * n\n    def find(self, x):\n        while self.p[x] != x:\n            self.p[x] = self.p[self.p[x]]\n            x = self.p[x]\n        return x\n    def unite(self, a, b):\n        a, b = self.find(a), self.find(b)\n        if a == b:\n            return False\n        if self.sz[a] < self.sz[b]:\n            a, b = b, a\n        self.p[b] = a\n        self.sz[a] += self.sz[b]\n        return True",
    ),
    (
        "dijk",
        "Dijkstra min-heap (Python)",
        "import heapq\nINF = 10**18\ndist = [INF] * n\ndist[src] = 0\npq = [(0, src)]\nwhile pq:\n    d, u = heapq.heappop(pq)\n    if d != dist[u]:\n        continue\n    for v, w in adj[u]:\n        if d + w < dist[v]:\n            dist[v] = d + w\n            heapq.heappush(pq, (dist[v], v))",
    ),
    (
        "bfs",
        "BFS com deque (Python)",
        "from collections import deque\ndist = [-1] * n\ndist[src] = 0\nq = deque([src])\nwhile q:\n    u = q.popleft()\n    for v in adj[u]:\n        if dist[v] == -1:\n            dist[v] = dist[u] + 1\n            q.append(v)",
    ),
];

// =============================================================================
// 3. Go to Symbol Extractor (`Ctrl+Shift+O`)
// =============================================================================

#[derive(Clone, Debug)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: &'static str,
    pub line: usize, // 1-based
}

pub fn extract_symbols(rope: &Rope, lang: Language) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let total = rope.line_count().min(10_000);
    if lang == Language::Markdown {
        let mut in_fence = false;
        for r in 0..total {
            let line = rope.line(r);
            let trimmed = line.trim();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) {
                let rest = &trimmed[hashes..];
                if rest.starts_with(' ') || rest.starts_with('\t') {
                    let title = rest.trim().trim_end_matches('#').trim();
                    if !title.is_empty() {
                        let kind = match hashes {
                            1 => "H1",
                            2 => "H2",
                            3 => "H3",
                            4 => "H4",
                            5 => "H5",
                            _ => "H6",
                        };
                        let indent = "  ".repeat(hashes.saturating_sub(1));
                        out.push(SymbolEntry {
                            name: format!("{}{}", indent, title),
                            kind,
                            line: r + 1,
                        });
                    }
                }
            }
        }
        return out;
    }
    for r in 0..total {
        let line = rope.line(r);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
            continue;
        }
        let line_no = r + 1;
        match lang {
            Language::Python => {
                if let Some(rest) = trimmed.strip_prefix("def ") {
                    if let Some(name) = rest.split('(').next().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                    }
                } else if let Some(rest) = trimmed.strip_prefix("async def ") {
                    if let Some(name) = rest.split('(').next().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                    }
                } else if let Some(rest) = trimmed.strip_prefix("class ") {
                    if let Some(name) = rest.split(['(', ':']).next().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "class", line: line_no });
                    }
                }
            }
            Language::Rust => {
                let s = trimmed
                    .strip_prefix("pub(crate) ")
                    .or_else(|| trimmed.strip_prefix("pub "))
                    .unwrap_or(trimmed);
                let s = s.strip_prefix("async ").unwrap_or(s);
                if let Some(rest) = s.strip_prefix("fn ") {
                    if let Some(name) = rest.split(['(', '<']).next().map(str::trim).filter(|n| !n.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                    }
                } else if let Some(rest) = s.strip_prefix("struct ") {
                    if let Some(name) = rest.split(['{', '<', '(', ';']).next().map(str::trim).filter(|n| !n.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "struct", line: line_no });
                    }
                } else if let Some(rest) = s.strip_prefix("enum ") {
                    if let Some(name) = rest.split(['{', '<']).next().map(str::trim).filter(|n| !n.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "enum", line: line_no });
                    }
                } else if let Some(rest) = s.strip_prefix("impl ") {
                    let sig = rest.split('{').next().unwrap_or(rest).trim();
                    if !sig.is_empty() {
                        out.push(SymbolEntry { name: sig.into(), kind: "impl", line: line_no });
                    }
                }
            }
            Language::CLike | Language::Java => {
                if let Some(rest) = trimmed.strip_prefix("#define ") {
                    if let Some(name) = rest.split(['(', ' ', '\t']).next().filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "macro", line: line_no });
                    }
                } else if let Some(rest) = trimmed.strip_prefix("struct ").or_else(|| trimmed.strip_prefix("class ")) {
                    let kind = if trimmed.starts_with("struct") { "struct" } else { "class" };
                    if let Some(name) = rest.split(['{', ':', ' ', ';']).next().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind, line: line_no });
                    }
                } else if trimmed.contains('(')
                    && !trimmed.starts_with("if")
                    && !trimmed.starts_with("for")
                    && !trimmed.starts_with("while")
                    && !trimmed.starts_with("switch")
                    && !trimmed.starts_with("return")
                    && !trimmed.starts_with("else")
                    && !trimmed.ends_with(';')
                    && (trimmed.ends_with('{') || trimmed.ends_with(')') || trimmed.ends_with("const {"))
                {
                    if let Some(before_paren) = trimmed.split('(').next() {
                        let name = before_paren
                            .split_whitespace()
                            .last()
                            .unwrap_or("")
                            .trim_start_matches(['*', '&']);
                        if !name.is_empty()
                            && is_ident_start(name.as_bytes()[0])
                            && !matches!(name, "if" | "for" | "while" | "switch" | "catch" | "auto")
                        {
                            out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                        }
                    }
                }
            }
            Language::Go => {
                if let Some(rest) = trimmed.strip_prefix("func ") {
                    let clean = if rest.starts_with('(') {
                        rest.split_once(')').map(|(_, b)| b.trim()).unwrap_or(rest)
                    } else {
                        rest
                    };
                    if let Some(name) = clean.split(['(', '[']).next().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                    }
                } else if let Some(rest) = trimmed.strip_prefix("type ") {
                    if let Some(name) = rest.split_whitespace().next() {
                        out.push(SymbolEntry { name: name.into(), kind: "type", line: line_no });
                    }
                }
            }
            Language::JsTs => {
                let s = trimmed.strip_prefix("export ").unwrap_or(trimmed);
                let s = s.strip_prefix("async ").unwrap_or(s);
                if let Some(rest) = s.strip_prefix("function ") {
                    if let Some(name) = rest.split(['(', '<']).next().map(str::trim).filter(|n| !n.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "fn", line: line_no });
                    }
                } else if let Some(rest) = s.strip_prefix("class ") {
                    if let Some(name) = rest.split(['{', ' ', '<']).next().map(str::trim).filter(|n| !n.is_empty()) {
                        out.push(SymbolEntry { name: name.into(), kind: "class", line: line_no });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// =============================================================================
// 4. Zero-Latency CP Pitfall Radar (0ms per-line checks)
// =============================================================================

pub fn detect_cp_pitfall(line: &str, lang: Language, file_has_custom_hash: bool) -> Option<&'static str> {
    if lang != Language::CLike {
        return None;
    }
    let code = strip_line_comment_and_strings(line);
    let trimmed = code.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    if contains_word(&code, "endl") {
        return Some("⚠ CP: 'endl' faz flush (use '\\n' p/ evitar TLE)");
    }
    if !file_has_custom_hash
        && (contains_word(&code, "unordered_map") || contains_word(&code, "unordered_set"))
    {
        return Some("⚠ CP: unordered_map e hackeavel no CF (use custom hash ou map)");
    }
    if has_int_shift_overflow(&code) {
        return Some("⚠ CP: '1 << k' (k>=31) da overflow em int (use '1LL << k')");
    }
    if has_assign_in_condition(&code) {
        return Some("⚠ CP: atribuicao '=' em condicao if/while (quis dizer '=='?)");
    }
    None
}

pub fn file_has_custom_hash(rope: &Rope) -> bool {
    let lim = rope.line_count().min(400);
    for r in 0..lim {
        let l = rope.line(r);
        if l.contains("splitmix64") || l.contains("custom_hash") || l.contains("struct chash") {
            return true;
        }
    }
    false
}

fn strip_line_comment_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let b = line.as_bytes();
    let mut i = 0;
    let mut in_q: Option<u8> = None;
    while i < b.len() {
        if let Some(q) = in_q {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_q = None;
            }
            out.push(' ');
            i += 1;
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            break;
        }
        if b[i] == b'"' || b[i] == b'\'' {
            in_q = Some(b[i]);
            out.push(' ');
            i += 1;
            continue;
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

fn contains_word(s: &str, word: &str) -> bool {
    let bytes = s.as_bytes();
    let wlen = word.len();
    let mut off = 0;
    while let Some(rel) = s[off..].find(word) {
        let idx = off + rel;
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right_ok = idx + wlen == bytes.len() || !is_ident_byte(bytes[idx + wlen]);
        if left_ok && right_ok {
            return true;
        }
        off = idx + wlen;
    }
    false
}

fn has_int_shift_overflow(code: &str) -> bool {
    let mut off = 0;
    while let Some(rel) = code[off..].find("<<") {
        let pos = off + rel;
        let left = code[..pos].trim_end();
        let right = code[pos + 2..].trim_start();
        let is_plain_one = left.ends_with('1')
            && !left.ends_with("LL")
            && !left.ends_with("ll")
            && left
                .as_bytes()
                .len()
                .checked_sub(2)
                .map_or(true, |idx| !is_ident_byte(left.as_bytes()[idx]));
        if is_plain_one {
            let digits: String = right.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(shift) = digits.parse::<usize>() {
                if shift >= 31 {
                    return true;
                }
            }
        }
        off = pos + 2;
    }
    false
}

fn has_assign_in_condition(code: &str) -> bool {
    for kw in ["if", "while"] {
        let mut off = 0;
        while let Some(rel) = code[off..].find(kw) {
            let idx = off + rel;
            let left_ok = idx == 0 || !is_ident_byte(code.as_bytes()[idx - 1]);
            let after_kw = idx + kw.len();
            let right_ok = after_kw < code.len() && !is_ident_byte(code.as_bytes()[after_kw]);
            if left_ok && right_ok {
                let rest = code[after_kw..].trim_start();
                if let Some(after_open) = rest.strip_prefix('(') {
                    // Extract balanced condition inside (...)
                    let mut depth = 1usize;
                    let mut end = None;
                    for (ci, ch) in after_open.char_indices() {
                        match ch {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(ci);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(e) = end {
                        let cond = &after_open[..e];
                        // Ignore C++17 `if (auto x = ...; ...)` or `if (int x = ...)`
                        let ctrim = cond.trim_start();
                        let is_init_decl = ctrim.contains(';')
                            || ctrim.starts_with("auto ")
                            || ctrim.starts_with("int ")
                            || ctrim.starts_with("long ")
                            || ctrim.starts_with("bool ")
                            || ctrim.starts_with("char ");
                        if !is_init_decl {
                            let cb = cond.as_bytes();
                            for i in 0..cb.len() {
                                if cb[i] == b'=' {
                                    let prev = if i > 0 { cb[i - 1] } else { b' ' };
                                    let next = if i + 1 < cb.len() { cb[i + 1] } else { b' ' };
                                    if !matches!(prev, b'=' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^')
                                        && next != b'='
                                    {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            off = after_kw;
        }
    }
    false
}

// =============================================================================
// 5. LeetCode Clean `Solution` Extractor
// =============================================================================

pub fn extract_leetcode_solution(rope: &Rope, lang: Language) -> Option<String> {
    let total = rope.line_count();
    let start_row = (0..total).find(|&r| {
        let t = rope.line(r);
        let tr = t.trim_start();
        tr.starts_with("class Solution") || tr.starts_with("struct Solution")
    })?;

    let mut lines = Vec::new();
    if lang == Language::Python {
        let base_indent = rope.line(start_row).chars().take_while(|c| *c == ' ' || *c == '\t').count();
        lines.push(rope.line(start_row));
        for r in (start_row + 1)..total {
            let l = rope.line(r);
            let tr = l.trim();
            if tr.is_empty() {
                lines.push(l);
                continue;
            }
            let ind = l.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            if ind <= base_indent {
                break;
            }
            if tr.starts_with("print(") && tr.contains("# dbg") {
                continue;
            }
            lines.push(l);
        }
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        return Some(lines.join("\n"));
    }

    // Brace-matched extraction for C++ / Java / JS / TS
    let mut depth = 0i32;
    let mut seen_open = false;
    let mut skip_local_ifdef = 0usize;
    for r in start_row..total {
        let l = rope.line(r);
        let tr = l.trim();
        if tr.starts_with("#ifdef LOCAL") {
            skip_local_ifdef += 1;
            continue;
        }
        if skip_local_ifdef > 0 {
            if tr.starts_with("#endif") {
                skip_local_ifdef -= 1;
            }
            continue;
        }
        if tr.starts_with("dbg(") {
            continue;
        }
        lines.push(l.clone());
        let code = strip_line_comment_and_strings(&l);
        for ch in code.chars() {
            if ch == '{' {
                depth += 1;
                seen_open = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        if seen_open && depth <= 0 {
            break;
        }
    }
    if seen_open {
        Some(lines.join("\n"))
    } else {
        None
    }
}

// =============================================================================
// 6. CP Practice Timer (Stopwatch & Countdown for LeetCode / Codeforces / ICPC)
// =============================================================================

#[derive(Clone, Debug)]
pub struct CpTimer {
    pub active: bool,
    pub running: bool,
    pub countdown_secs: Option<u64>,
    accumulated: Duration,
    started_at: Option<Instant>,
}

impl Default for CpTimer {
    fn default() -> Self {
        Self {
            active: false,
            running: false,
            countdown_secs: None,
            accumulated: Duration::ZERO,
            started_at: None,
        }
    }
}

impl CpTimer {
    pub fn start_stopwatch(&mut self) {
        self.active = true;
        self.running = true;
        self.countdown_secs = None;
        self.accumulated = Duration::ZERO;
        self.started_at = Some(Instant::now());
    }

    pub fn start_countdown(&mut self, minutes: u64) {
        self.active = true;
        self.running = true;
        self.countdown_secs = Some(minutes * 60);
        self.accumulated = Duration::ZERO;
        self.started_at = Some(Instant::now());
    }

    pub fn toggle_pause(&mut self) {
        if !self.active {
            self.start_stopwatch();
            return;
        }
        if self.running {
            if let Some(st) = self.started_at.take() {
                self.accumulated += st.elapsed();
            }
            self.running = false;
        } else {
            self.started_at = Some(Instant::now());
            self.running = true;
        }
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn elapsed_secs(&self) -> u64 {
        let extra = self.started_at.map(|s| s.elapsed()).unwrap_or(Duration::ZERO);
        (self.accumulated + extra).as_secs()
    }

    /// Returns `(display_label, is_expired)` for rendering in the bottom status bar.
    pub fn badge(&self) -> Option<(String, bool)> {
        if !self.active {
            return None;
        }
        let elapsed = self.elapsed_secs();
        let pause_tag = if self.running { "" } else { " ⏸" };
        if let Some(target) = self.countdown_secs {
            if elapsed >= target {
                return Some((format!("⏳ 00:00 FIM!{}", pause_tag), true));
            }
            let rem = target - elapsed;
            Some((format!("⏳ {}{}", format_hms(rem), pause_tag), false))
        } else {
            Some((format!("⏱ {}{}", format_hms(elapsed), pause_tag), false))
        }
    }
}

fn format_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

// =============================================================================
// Unit Tests
// =============================================================================

// =============================================================================
// 7. Native 0ms DSA Solution Formatter (Shift+Alt+F / Ctrl+Alt+F)
// =============================================================================

#[derive(Debug, Clone, Copy)]
struct SwitchCtx {
    /// Brace depth right inside `switch (...) {` (where `case` / `default` labels live).
    body_depth: usize,
    /// True after a multi-line `case ...:` / `default:` label so its body indents +1 deeper.
    in_case: bool,
}

#[derive(Debug, Clone, Copy)]
struct SingleStmt {
    /// Brace depth where this brace-less control header lives.
    depth: usize,
    /// True for `if (...)` / `else if (...)` so a following `else` binds to the innermost open `if`.
    is_if: bool,
}

/// Format a competitive programming / DSA solution cleanly in-memory:
/// - Brace-aware indentation (4 spaces for C++/Rust/Java/Python), respecting strings & comments
/// - Hierarchical `switch` / `case` / `default` indentation (`case` +1 inside `switch`, body +2)
/// - Preserves brace-less single-statement `if` / `else` / `for` / `while` indentation
/// - Clean operator/comma/for-semicolon/range-for/keyword spacing (`if (a == b) {`, `cin >> a;`, `(l + r) / 2`)
/// - Keeps braced initializer lists tight (`min({a, b})`, `= {1, 2, 3}`, `push_back({v, w})`),
///   unary `-`/`+` after keywords (`return -1;`, `case -1:`), C++14 digit separators (`1'000'000'007`),
///   `#include <...>`, `vector<pair<int, int>>`, `operator<`, `1e-9`, `++i`, `->`, `::`
/// - Removes trailing whitespace & collapses excessive blank lines
pub fn format_dsa_solution(rope: &Rope, lang: Language, tab_w: usize) -> String {
    let tab_w = tab_w.max(2);
    let total = rope.line_count();
    let mut raw_lines: Vec<String> = (0..total).map(|r| rope.line(r)).collect();

    // Trim trailing empty lines & leading empty lines
    while raw_lines.first().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.remove(0);
    }
    while raw_lines.last().is_some_and(|l| l.trim().is_empty()) {
        raw_lines.pop();
    }
    if raw_lines.is_empty() {
        return String::new();
    }

    let is_brace_lang = matches!(
        lang,
        Language::CLike | Language::Rust | Language::Java | Language::Go | Language::JsTs
    );

    if !is_brace_lang {
        // Python / general clean hygiene: expand leading tabs, strip trailing ws, collapse >1 blank lines
        let mut out: Vec<String> = Vec::with_capacity(raw_lines.len());
        let mut prev_blank = false;
        let tab_spaces = " ".repeat(tab_w);
        for line in raw_lines {
            let trimmed_end = line.trim_end_matches([' ', '\t']);
            if trimmed_end.is_empty() {
                if !prev_blank {
                    out.push(String::new());
                    prev_blank = true;
                }
                continue;
            }
            prev_blank = false;
            let lead_end = trimmed_end
                .find(|c: char| c != ' ' && c != '\t')
                .unwrap_or(trimmed_end.len());
            let lead = trimmed_end[..lead_end].replace('\t', &tab_spaces);
            out.push(format!("{}{}", lead, &trimmed_end[lead_end..]));
        }
        let mut res = out.join("\n");
        res.push('\n');
        return res;
    }

    let mut out: Vec<String> = Vec::with_capacity(raw_lines.len());
    let mut indent_level: usize = 0;
    let mut in_block_comment = false;
    let mut in_preproc_cont = false;
    let mut prev_blank = false;
    let mut switch_stack: Vec<SwitchCtx> = Vec::new();
    let mut pending_switch = false;
    // Open brace-less single-statement headers (`for (...)`, `if (...)`, `else`, `while (...)`)
    let mut single_stmt_stack: Vec<SingleStmt> = Vec::new();

    for (line_idx, raw) in raw_lines.iter().enumerate() {
        let trimmed_end = raw.trim_end_matches([' ', '\t']);
        if trimmed_end.is_empty() {
            if !prev_blank {
                out.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        // Multi-line `#define ... \` continuation: keep verbatim (trimmed end) without touching indent stacks
        if in_preproc_cont {
            out.push(trimmed_end.to_string());
            in_preproc_cont = trimmed_end.ends_with('\\');
            continue;
        }

        let trimmed = trimmed_end.trim_start_matches([' ', '\t']);
        if in_block_comment {
            let switch_extra = switch_stack.iter().filter(|s| s.in_case).count();
            let pad = " ".repeat((indent_level + switch_extra + single_stmt_stack.len()) * tab_w);
            let line_out = if trimmed.starts_with('*') {
                format!("{} {}", pad, trimmed)
            } else {
                format!("{}{}", pad, trimmed)
            };
            out.push(line_out);
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }

        // Preprocessor directives (`#include`, `#define`, `#ifdef`, `#pragma`) stay at col 0
        if lang == Language::CLike && trimmed.starts_with('#') {
            out.push(trimmed.to_string());
            in_preproc_cont = trimmed.ends_with('\\');
            continue;
        }

        let is_comment_only = trimmed.starts_with("//") || trimmed.starts_with("/*");
        let formatted_body = if is_comment_only {
            trimmed.to_string()
        } else {
            format_dsa_code_line(trimmed, lang)
        };
        let code_no_comment = if is_comment_only {
            ""
        } else {
            split_trailing_line_comment(&formatted_body, lang).0.trim()
        };

        // Count leading closing braces `}` on this line to dedent BEFORE emitting
        let leading_closes = code_no_comment.chars().take_while(|&c| c == '}').count();
        let line_brace_depth = indent_level.saturating_sub(leading_closes);

        // Pop any `switch` contexts whose closing `}` just appeared on this line
        while switch_stack
            .last()
            .is_some_and(|ctx| line_brace_depth < ctx.body_depth)
        {
            switch_stack.pop();
        }
        // Pop any brace-less single-stmt contexts whose enclosing block just closed
        while single_stmt_stack
            .last()
            .is_some_and(|st| line_brace_depth < st.depth)
        {
            single_stmt_stack.pop();
        }
        // Allman-style `{` on the line right after a brace-less `if`/`for`/`while`/`else` aligns with the header
        if code_no_comment.starts_with('{')
            && single_stmt_stack
                .last()
                .is_some_and(|st| st.depth == line_brace_depth)
        {
            single_stmt_stack.pop();
        }

        // Classify labels (`case ...:` / `default:` inside `switch`, and `public:` / `private:` / `protected:`)
        let case_colon = if !is_comment_only {
            find_case_label_colon(code_no_comment, lang)
        } else {
            None
        };
        let in_current_switch = case_colon.is_some()
            && switch_stack
                .last()
                .is_some_and(|ctx| ctx.body_depth == line_brace_depth);
        let is_access = !is_comment_only && is_access_specifier(code_no_comment);

        // Clear any stale single-statement indents if we hit a label at the same brace depth
        if in_current_switch || is_access {
            while single_stmt_stack
                .last()
                .is_some_and(|st| st.depth >= line_brace_depth)
            {
                single_stmt_stack.pop();
            }
        }

        let switch_extra = if in_current_switch {
            // `case` / `default` aligns directly inside its own `switch` (+1), inheriting any outer switches
            switch_stack[..switch_stack.len() - 1]
                .iter()
                .filter(|s| s.in_case)
                .count()
        } else {
            switch_stack.iter().filter(|s| s.in_case).count()
        };
        let single_extra = single_stmt_stack.len();

        let eff_indent = if is_access {
            line_brace_depth
                .saturating_sub(1)
                .saturating_add(switch_extra)
                .saturating_add(single_extra)
        } else {
            line_brace_depth
                .saturating_add(switch_extra)
                .saturating_add(single_extra)
        };

        let pad = " ".repeat(eff_indent * tab_w);
        out.push(format!("{}{}", pad, formatted_body));

        // Update brace depth for subsequent lines (ignoring strings, chars, digit separators, and comments)
        let (net_open, net_close, ended_in_comment) = count_braces_in_line(&formatted_body, lang);
        in_block_comment = ended_in_comment;
        let rem_closes = net_close.saturating_sub(leading_closes);
        let new_indent = line_brace_depth
            .saturating_add(net_open)
            .saturating_sub(rem_closes);

        if !is_comment_only {
            // Update `switch` stack state
            if in_current_switch {
                if let (Some(colon_idx), Some(top)) = (case_colon, switch_stack.last_mut()) {
                    let after_colon = code_no_comment[colon_idx + 1..].trim();
                    if net_open > rem_closes {
                        // `case 'H': {` — the brace itself supplies the +1 indent
                        top.in_case = false;
                    } else if after_colon.is_empty() {
                        // Multi-line `case 'H':` — subsequent statements indent +1 inside case
                        top.in_case = true;
                    } else if after_colon.ends_with(';') {
                        // Self-contained single-line `case 'H': g = 0; break;` closes the case;
                        // partial `case 'H': g = 0;` keeps `in_case = true` so a following `break;` indents cleanly.
                        top.in_case = !(after_colon.contains("break;")
                            || after_colon.contains("return")
                            || after_colon.contains("continue;"));
                    } else {
                        top.in_case = true;
                    }
                }
            }

            if starts_switch_header(code_no_comment) {
                if net_open > rem_closes {
                    switch_stack.push(SwitchCtx {
                        body_depth: new_indent,
                        in_case: false,
                    });
                    pending_switch = false;
                } else if net_open == 0 && !code_no_comment.ends_with(';') {
                    pending_switch = true;
                }
            } else if pending_switch {
                if net_open > rem_closes {
                    switch_stack.push(SwitchCtx {
                        body_depth: new_indent,
                        in_case: false,
                    });
                }
                pending_switch = false;
            }

            // Update brace-less single-statement stack (`if`/`else`/`for`/`while` without `{`)
            if let Some(is_if) = classify_braceless_control_header(code_no_comment) {
                single_stmt_stack.push(SingleStmt {
                    depth: new_indent,
                    is_if,
                });
            } else if !in_current_switch
                && !is_access
                && single_stmt_stack
                    .last()
                    .is_some_and(|st| new_indent <= st.depth)
                && (code_no_comment.ends_with(';') || code_no_comment.ends_with('}'))
            {
                if next_code_line_starts_with_else(&raw_lines[line_idx + 1..]) {
                    // Dangling-else rule: bind `else` to the innermost open `if` (preserving enclosing `for`/`while`)
                    if let Some(pos) = single_stmt_stack
                        .iter()
                        .rposition(|st| st.depth >= new_indent && st.is_if)
                    {
                        single_stmt_stack.truncate(pos);
                    } else if !code_no_comment.ends_with('}') {
                        while single_stmt_stack
                            .last()
                            .is_some_and(|st| new_indent <= st.depth)
                        {
                            single_stmt_stack.pop();
                        }
                    }
                } else {
                    while single_stmt_stack
                        .last()
                        .is_some_and(|st| new_indent <= st.depth)
                    {
                        single_stmt_stack.pop();
                    }
                }
            }
        }

        indent_level = new_indent;
    }

    let mut res = out.join("\n");
    res.push('\n');
    res
}

fn is_access_specifier(code: &str) -> bool {
    matches!(code, "public:" | "private:" | "protected:")
}

fn starts_switch_header(code: &str) -> bool {
    if let Some(rest) = code.trim_start().strip_prefix("switch") {
        return rest.trim_start().starts_with('(');
    }
    false
}

/// True when `b[i]` is a C++14 digit separator (`1'000'000'007`, `0xFF'AA`), NOT a char literal.
fn is_digit_separator(b: &[u8], i: usize) -> bool {
    if i == 0 || i + 1 >= b.len() || b[i] != b'\'' {
        return false;
    }
    if !b[i - 1].is_ascii_hexdigit() || !b[i + 1].is_ascii_hexdigit() {
        return false;
    }
    let mut j = i - 1;
    while j > 0 && (b[j].is_ascii_alphanumeric() || b[j] == b'\'' || b[j] == b'.') {
        j -= 1;
    }
    let start = if b[j].is_ascii_alphanumeric() { j } else { j + 1 };
    b.get(start).is_some_and(|c| c.is_ascii_digit())
}

/// True when `b[i]` is a Rust lifetime tick (`'a`, `'static`) rather than a char literal (`'a'`, `'\n'`).
fn is_rust_lifetime_quote(b: &[u8], i: usize, lang: Language) -> bool {
    if lang != Language::Rust || b[i] != b'\'' || i + 1 >= b.len() {
        return false;
    }
    if b[i + 1] == b'\\' {
        return false;
    }
    // Char literal is `'x'` (closing quote right after single char/UTF-8 scalar); lifetimes are `'a `, `'static`, etc.
    let s = std::str::from_utf8(&b[i + 1..]).unwrap_or("");
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let next_after = chars.next();
    (first.is_ascii_alphabetic() || first == '_') && next_after != Some('\'')
}

/// If `code` (without trailing `//` comment) starts with a `case ...:` or `default:` label,
/// returns the byte offset of that label's `:`.
fn find_case_label_colon(code: &str, lang: Language) -> Option<usize> {
    let b = code.as_bytes();
    if let Some(rest) = code.strip_prefix("default") {
        let ws = rest.len() - rest.trim_start().len();
        let idx = "default".len() + ws;
        if b.get(idx) == Some(&b':') && b.get(idx + 1) != Some(&b':') {
            return Some(idx);
        }
        return None;
    }
    let after_case = code.strip_prefix("case")?;
    if !after_case.starts_with([' ', '\t', '(']) {
        return None;
    }
    let mut i = "case".len();
    let mut in_str: Option<u8> = None;
    let mut in_block = false;
    let mut pdepth = 0usize;
    while i < b.len() {
        if in_block {
            if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_str {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            in_block = true;
            i += 2;
            continue;
        }
        if b[i] == b'"'
            || (b[i] == b'\''
                && !is_digit_separator(b, i)
                && !is_rust_lifetime_quote(b, i, lang))
        {
            in_str = Some(b[i]);
            i += 1;
            continue;
        }
        if b[i] == b'(' {
            pdepth += 1;
        } else if b[i] == b')' {
            pdepth = pdepth.saturating_sub(1);
        } else if b[i] == b':' && pdepth == 0 {
            if i + 1 < b.len() && b[i + 1] == b':' {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Returns `Some(is_if)` when `code` (without trailing `//` comment) is a brace-less control header
/// whose single body statement sits on the following line (`if`/`else if` -> `Some(true)`,
/// `for`/`while`/`else`/`do` -> `Some(false)`).
fn classify_braceless_control_header(code: &str) -> Option<bool> {
    let c = code.trim();
    if c.is_empty() || c.ends_with([';', '{', '}', ':', ',']) {
        return None;
    }
    let s = c.trim_start_matches('}').trim_start();
    if s == "else" || s == "do" {
        return Some(false);
    }
    let (is_if, rest) = if let Some(r) = s.strip_prefix("else") {
        let r = r.trim_start();
        let r2 = r.strip_prefix("if")?.trim_start();
        (true, r2.strip_prefix("constexpr").map(str::trim_start).unwrap_or(r2))
    } else if let Some(r) = s.strip_prefix("if") {
        let r = r.trim_start();
        (true, r.strip_prefix("constexpr").map(str::trim_start).unwrap_or(r))
    } else if let Some(r) = s.strip_prefix("for") {
        (false, r.trim_start())
    } else if let Some(r) = s.strip_prefix("while") {
        (false, r.trim_start())
    } else {
        return None;
    };

    if !rest.starts_with('(') {
        return None;
    }
    let b = rest.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_str: Option<u8> = None;
    while i < b.len() {
        if let Some(q) = in_str {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b[i] == b'"' || (b[i] == b'\'' && !is_digit_separator(b, i)) {
            in_str = Some(b[i]);
            i += 1;
            continue;
        }
        if b[i] == b'(' {
            depth += 1;
        } else if b[i] == b')' {
            depth -= 1;
            if depth == 0 {
                return (i + 1 == b.len()).then_some(is_if);
            }
        }
        i += 1;
    }
    None
}

fn next_code_line_starts_with_else(remaining: &[String]) -> bool {
    for line in remaining {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('#') {
            continue;
        }
        if let Some(rest) = t.strip_prefix("else") {
            return rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        }
        return false;
    }
    false
}

fn count_braces_in_line(line: &str, lang: Language) -> (usize, usize, bool) {
    let b = line.as_bytes();
    let len = b.len();
    let mut i = 0usize;
    let mut open = 0usize;
    let mut close = 0usize;
    let mut in_str: Option<u8> = None;
    let mut in_block = false;

    while i < len {
        if in_block {
            if b[i] == b'*' && i + 1 < len && b[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_str {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b[i] == b'/' && i + 1 < len {
            if b[i + 1] == b'/' {
                break;
            }
            if b[i + 1] == b'*' {
                in_block = true;
                i += 2;
                continue;
            }
        }
        if b[i] == b'"'
            || (b[i] == b'\''
                && !is_digit_separator(b, i)
                && !is_rust_lifetime_quote(b, i, lang))
        {
            in_str = Some(b[i]);
            i += 1;
            continue;
        }
        if b[i] == b'{' {
            open += 1;
        } else if b[i] == b'}' {
            close += 1;
        }
        i += 1;
    }
    (open, close, in_block)
}

/// Format a single non-preprocessor, non-comment-only code line according to clean DSA style,
/// preserving string/char literals and inline comments verbatim.
fn format_dsa_code_line(line: &str, lang: Language) -> String {
    // Split off trailing `// ...` comment (if any) outside strings/chars
    let (code_part, comment_part) = split_trailing_line_comment(line, lang);
    let formatted_code = format_dsa_code_segment(code_part.trim_end(), lang);
    match comment_part {
        Some(cmt) => {
            if formatted_code.is_empty() {
                cmt.to_string()
            } else {
                format!("{}  {}", formatted_code, cmt.trim_start())
            }
        }
        None => formatted_code,
    }
}

fn split_trailing_line_comment(line: &str, lang: Language) -> (&str, Option<&str>) {
    let b = line.as_bytes();
    let mut i = 0usize;
    let mut in_str: Option<u8> = None;
    let mut in_block = false;
    while i < b.len() {
        if in_block {
            if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_str {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() {
            if b[i + 1] == b'/' {
                return (&line[..i], Some(&line[i..]));
            }
            if b[i + 1] == b'*' {
                in_block = true;
                i += 2;
                continue;
            }
        }
        if b[i] == b'"'
            || (b[i] == b'\''
                && !is_digit_separator(b, i)
                && !is_rust_lifetime_quote(b, i, lang))
        {
            in_str = Some(b[i]);
        }
        i += 1;
    }
    (line, None)
}

/// Inspect the `{ ... }` starting at `s[0]` (after `{`) to classify whether it is an inline
/// statement block (`{ return 0; }`, needs inner spaces) vs a braced initializer list
/// (`{1, 2, 3}`, `min({a, b})`, `push_back({v, w})`, stays tight) vs empty `{}` vs multi-line opener.
fn inline_brace_is_statement_block(after_open: &str, lang: Language) -> bool {
    let b = after_open.as_bytes();
    let mut i = 0usize;
    let mut depth = 1usize;
    let mut in_str: Option<u8> = None;
    let mut in_block = false;
    let mut has_semi = false;
    let mut has_non_ws = false;

    while i < b.len() {
        if in_block {
            if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_str {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            in_block = true;
            has_non_ws = true;
            i += 2;
            continue;
        }
        if b[i] == b'"'
            || (b[i] == b'\''
                && !is_digit_separator(b, i)
                && !is_rust_lifetime_quote(b, i, lang))
        {
            in_str = Some(b[i]);
            has_non_ws = true;
            i += 1;
            continue;
        }
        if b[i] == b'{' {
            depth += 1;
            has_non_ws = true;
        } else if b[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                if !has_non_ws {
                    return false; // empty `{}` stays tight
                }
                return if lang == Language::Rust {
                    true
                } else {
                    has_semi
                };
            }
        } else if !b[i].is_ascii_whitespace() {
            has_non_ws = true;
            if b[i] == b';' {
                has_semi = true;
            }
        }
        i += 1;
    }
    // Multi-line opener (no matching `}` on this line)
    true
}

fn format_dsa_code_segment(s: &str, lang: Language) -> String {
    let b = s.as_bytes();
    let len = b.len();
    let mut out = String::with_capacity(len + 16);
    let mut i = 0usize;
    let mut in_for_header = false;
    let mut for_paren_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut template_depth = 0usize;
    let mut brace_is_block_stack: Vec<bool> = Vec::new();
    let case_label_colon = find_case_label_colon(s, lang);

    let last_non_ws = |buf: &str| -> Option<u8> {
        buf.as_bytes().iter().rev().copied().find(|c| *c != b' ')
    };
    let ensure_space = |buf: &mut String| {
        if !buf.is_empty() && !buf.ends_with(' ') {
            buf.push(' ');
        }
    };
    let prev_word = |buf: &str| -> String {
        let trimmed = buf.trim_end();
        let start = trimmed
            .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .map(|p| p + 1)
            .unwrap_or(0);
        trimmed[start..].to_string()
    };

    while i < len {
        // Preserve string / char literals verbatim (skipping C++14 digit separators & Rust lifetimes)
        if b[i] == b'"'
            || (b[i] == b'\''
                && !is_digit_separator(b, i)
                && !is_rust_lifetime_quote(b, i, lang))
        {
            let q = b[i];
            let start = i;
            i += 1;
            while i < len {
                if b[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&s[start..i]);
            continue;
        }

        // Preserve `/* ... */` inline block comments verbatim
        if b[i] == b'/' && i + 1 < len && b[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push_str(&s[start..i]);
            continue;
        }

        // Collapse multiple horizontal spaces to a single space
        if b[i] == b' ' || b[i] == b'\t' {
            ensure_space(&mut out);
            while i < len && (b[i] == b' ' || b[i] == b'\t') {
                i += 1;
            }
            continue;
        }

        // Preserve C++ operator overload tokens tightly (`operator<`, `operator==`, `operator+`, etc.)
        if prev_word(&out) == "operator" && !out.ends_with(' ') {
            if i + 2 < len && matches!(&s[i..i + 3], "<<=" | ">>=" | "<=>") {
                out.push_str(&s[i..i + 3]);
                i += 3;
                continue;
            }
            if i + 1 < len
                && matches!(
                    &s[i..i + 2],
                    "==" | "!=" | "<=" | ">=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|="
                        | "^=" | "<<" | ">>" | "&&" | "||" | "++" | "--" | "->" | "()" | "[]"
                )
            {
                out.push_str(&s[i..i + 2]);
                i += 2;
                continue;
            }
            if matches!(
                b[i],
                b'<' | b'>' | b'=' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'~'
                    | b'!'
            ) {
                out.push(b[i] as char);
                i += 1;
                continue;
            }
        }

        // Track `(` and `)` + clean space after control keywords `if(`, `for(`, `while(`, `switch(`, `catch(`
        if b[i] == b'(' {
            let pw = prev_word(&out);
            if matches!(pw.as_str(), "if" | "for" | "while" | "switch" | "catch") {
                ensure_space(&mut out);
                if pw == "for" && !in_for_header {
                    in_for_header = true;
                    for_paren_depth = paren_depth + 1;
                }
            }
            paren_depth += 1;
            out.push('(');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            continue;
        }
        if b[i] == b')' {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push(')');
            if in_for_header && paren_depth == for_paren_depth {
                in_for_header = false;
            }
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        // Opening brace `{`: distinguish inline statement blocks (`{ return 0; }`) from braced
        // initializer lists (`min({a, b})`, `= {1, 2, 3}`, `push_back({v, w})`, `Point{1, 2}`)
        if b[i] == b'{' {
            template_depth = 0;
            let is_block = inline_brace_is_statement_block(&s[i + 1..], lang);
            if let Some(prev) = last_non_ws(&out) {
                if matches!(prev, b'(' | b'[' | b'{') {
                    // Tight after `(`, `[`, `{` (e.g. `min({a, b})`, `{{1, 0}, {0, 1}}`)
                    while out.ends_with(' ') {
                        out.pop();
                    }
                } else if !is_block
                    && !out.ends_with(' ')
                    && (prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'>')
                    && !matches!(
                        prev_word(&out).as_str(),
                        "return" | "co_return" | "else" | "do" | "try" | "struct" | "class"
                            | "enum" | "union" | "namespace"
                    )
                {
                    // Preserve tight C++ uniform initialization (`Point{1, 2}`, `vector<int>{n, 0}`, `int x{0};`)
                } else {
                    ensure_space(&mut out);
                }
            }
            brace_is_block_stack.push(is_block);
            out.push('{');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if is_block && i < len && !matches!(b[i], b'}' | b';' | b',') {
                out.push(' ');
            }
            continue;
        }

        // Closing brace `}`: tight for initializer lists, spaced for single-line statement blocks
        if b[i] == b'}' {
            template_depth = 0;
            let is_block = brace_is_block_stack.pop().unwrap_or(true);
            while out.ends_with(' ') {
                out.pop();
            }
            if is_block && !out.is_empty() && !out.ends_with('{') {
                out.push(' ');
            }
            out.push('}');
            i += 1;
            if i < len && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
                out.push(' ');
            }
            continue;
        }

        // Comma: no space before, single space after (unless followed by `)`/`}`/`]`)
        if b[i] == b',' {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push(',');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if i < len && !matches!(b[i], b')' | b'}' | b']') {
                out.push(' ');
            }
            continue;
        }

        // Semicolon: no space before; single space after when inside `for (...)` or multiple statements on a line
        if b[i] == b';' {
            template_depth = 0;
            while out.ends_with(' ') {
                out.pop();
            }
            out.push(';');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if i < len && (in_for_header || !matches!(b[i], b')' | b'}')) {
                out.push(' ');
            }
            continue;
        }

        // Preserve `->`, `::`, `++`, `--` tightly
        if i + 1 < len
            && ((b[i] == b'-' && b[i + 1] == b'>')
                || (b[i] == b':' && b[i + 1] == b':')
                || (b[i] == b'+' && b[i + 1] == b'+')
                || (b[i] == b'-' && b[i + 1] == b'-'))
        {
            out.push(b[i] as char);
            out.push(b[i + 1] as char);
            i += 2;
            continue;
        }

        // Single `:` in `case ...:` / `default:` labels and C++/Java range-based `for (auto& x : v)`
        if b[i] == b':' {
            if case_label_colon == Some(i) {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push(':');
                i += 1;
                while i < len && b[i] == b' ' {
                    i += 1;
                }
                if i < len {
                    out.push(' ');
                }
                continue;
            }
            if in_for_header && paren_depth == for_paren_depth && lang != Language::Rust {
                ensure_space(&mut out);
                out.push(':');
                i += 1;
                while i < len && b[i] == b' ' {
                    i += 1;
                }
                if i < len && b[i] != b')' {
                    out.push(' ');
                }
                continue;
            }
        }

        // 3-char operators (`<<=`, `>>=`, `<=>`, `===`, `!==`) BEFORE 2-char operators
        if i + 2 < len {
            let three = &s[i..i + 3];
            if matches!(three, "<<=" | ">>=" | "<=>" | "===" | "!==") {
                ensure_space(&mut out);
                out.push_str(three);
                i += 3;
                while i < len && b[i] == b' ' {
                    i += 1;
                }
                if i < len && !matches!(b[i], b';' | b')' | b',' | b']') {
                    out.push(' ');
                }
                continue;
            }
        }

        // Multi-char binary/comparison/assignment/stream operators
        if i + 1 < len {
            let two = &s[i..i + 2];
            if matches!(
                two,
                "==" | "!=" | "<=" | ">=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|="
                    | "^=" | "<<" | ">>" | "&&" | "||" | "=>"
            ) {
                // Keep `>>` tight when closing nested templates like `vector<vector<int>>`
                if two == ">>" && template_depth >= 2 {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push_str(">>");
                    template_depth -= 2;
                    i += 2;
                } else {
                    ensure_space(&mut out);
                    out.push_str(two);
                    i += 2;
                    while i < len && b[i] == b' ' {
                        i += 1;
                    }
                    if i < len && !matches!(b[i], b';' | b')' | b',' | b']') {
                        out.push(' ');
                    }
                }
                continue;
            }
        }

        // Single `=` assignment (not `==`, `!=`, `<=`, `>=`, `=>`)
        if b[i] == b'=' {
            ensure_space(&mut out);
            out.push('=');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if i < len {
                out.push(' ');
            }
            continue;
        }

        // Single `<` or `>` comparison vs template angle brackets
        if b[i] == b'<' {
            let pw = prev_word(&out);
            let prev = last_non_ws(&out);
            let attached_ident_or_turbo = (!out.ends_with(' ') || pw == "template")
                && (prev == Some(b':')
                    || (!pw.is_empty()
                        && !pw.as_bytes()[0].is_ascii_digit()
                        && !matches!(
                            pw.as_str(),
                            "return" | "if" | "while" | "for" | "case" | "else" | "throw"
                                | "and" | "or" | "not"
                        )));
            if attached_ident_or_turbo && has_matching_template_gt(&s[i + 1..], lang) {
                template_depth += 1;
                out.push('<');
                i += 1;
                continue;
            }
            ensure_space(&mut out);
            out.push('<');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if i < len && !matches!(b[i], b';' | b')' | b',' | b']') {
                out.push(' ');
            }
            continue;
        }
        if b[i] == b'>' {
            if template_depth > 0 {
                while out.ends_with(' ') {
                    out.pop();
                }
                template_depth -= 1;
                out.push('>');
                i += 1;
                continue;
            }
            ensure_space(&mut out);
            out.push('>');
            i += 1;
            while i < len && b[i] == b' ' {
                i += 1;
            }
            if i < len && !matches!(b[i], b';' | b')' | b',' | b']') {
                out.push(' ');
            }
            continue;
        }

        // Binary `+` or `-` (skipping unary `-1`/`+x`, keywords `return -1;`/`case -1:`, scientific `1e-9`, `++`/`--`)
        if b[i] == b'+' || b[i] == b'-' {
            let prev = last_non_ws(&out);
            let pw = prev_word(&out);
            let is_sci = !out.ends_with(' ')
                && prev.is_some_and(|c| c == b'e' || c == b'E')
                && pw.as_bytes().first().is_some_and(|c| c.is_ascii_digit());
            let prev_is_unary_kw = matches!(
                pw.as_str(),
                "return" | "case" | "else" | "throw" | "co_return" | "yield" | "await" | "delete"
                    | "new" | "sizeof"
            );
            let is_binary = !is_sci
                && !prev_is_unary_kw
                && prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b')' | b']' | b'_'));
            if is_binary {
                ensure_space(&mut out);
                out.push(b[i] as char);
                i += 1;
                while i < len && b[i] == b' ' {
                    i += 1;
                }
                if i < len {
                    out.push(' ');
                }
                continue;
            }
        }

        // Binary `/` and `%` (skipping `/` in JS/TS for regex safety; `//`, `/*`, `/=`, `%=` already handled above)
        if b[i] == b'%' || (b[i] == b'/' && lang != Language::JsTs) {
            let prev = last_non_ws(&out);
            let pw = prev_word(&out);
            let prev_is_unary_kw = matches!(
                pw.as_str(),
                "return" | "case" | "else" | "throw" | "co_return"
            );
            if !prev_is_unary_kw
                && prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b')' | b']' | b'_'))
            {
                ensure_space(&mut out);
                out.push(b[i] as char);
                i += 1;
                while i < len && b[i] == b' ' {
                    i += 1;
                }
                if i < len {
                    out.push(' ');
                }
                continue;
            }
        }

        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out.trim_end().to_string()
}

fn has_matching_template_gt(after: &str, lang: Language) -> bool {
    let mut depth = 1i32;
    let mut pdepth = 0usize;
    let b = after.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'(' => pdepth += 1,
            b')' => {
                if pdepth == 0 {
                    // Unmatched `)` like `(a < b) + (c > d)` -> comparison, NOT a template!
                    return false;
                }
                pdepth -= 1;
            }
            b'<' => {
                if i + 1 < b.len() && b[i + 1] == b'<' {
                    return false;
                }
                depth += 1;
            }
            b'>' => {
                if pdepth == 0 {
                    // Reject spaced comparison `c > d` (allow C++98 nested `> >` where prev non-ws is `>`)
                    if i > 0 && b[i - 1] == b' ' {
                        let prev_non_ws = b[..i].iter().rev().copied().find(|c| *c != b' ');
                        if prev_non_ws != Some(b'>') {
                            return false;
                        }
                    }
                    depth -= 1;
                    if depth == 0 {
                        // A template's closing `>` is never directly attached to an alphanumeric operand (`c>d`)
                        return b
                            .get(i + 1)
                            .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_');
                    }
                }
            }
            b'&' if i + 1 < b.len() && b[i + 1] == b'&' => return false,
            b'|' if i + 1 < b.len() && b[i + 1] == b'|' => return false,
            b'\'' if !is_digit_separator(b, i) && !is_rust_lifetime_quote(b, i, lang) => {
                return false;
            }
            b';' | b'{' | b'}' | b'=' | b'"' | b'?' => return false,
            _ => {}
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autocomplete_ranks_declared_vars_and_respects_min_len() {
        let src = "int main() {\n    int idx = 0;\n    long long answer = 42;\n    vector<int> visited(10);\n    vi\n}\n";
        let rope = Rope::from_str(src);
        let cursor = rope.line_col_to_byte(4, 6); // after "    vi"
        let pop = compute_completions(&rope, cursor, Language::CLike, 4, false, false)
            .expect("expected popup for 'vi'");
        assert_eq!(pop.items[0].label, "visited");
        assert_eq!(pop.items[0].kind, CompletionKind::DeclaredVar);
        assert_eq!(pop.ghost_suffix(), Some("sited"));

        // Short 3-char var `idx` should NOT auto-trigger when min_len=4
        let src2 = "int idx = 0;\nid";
        let rope2 = Rope::from_str(src2);
        let c2 = rope2.line_col_to_byte(1, 2);
        let pop2 = compute_completions(&rope2, c2, Language::CLike, 4, false, false);
        assert!(pop2.map_or(true, |p| !p.items.iter().any(|it| it.label == "idx")));
    }

    #[test]
    fn autocomplete_member_stl_and_exam_mode_blocks_snippets() {
        let src = "vector<int> dp;\ndp.em";
        let rope = Rope::from_str(src);
        let c = rope.line_col_to_byte(1, 5);
        let pop = compute_completions(&rope, c, Language::CLike, 4, false, false).unwrap();
        assert_eq!(pop.items[0].label, "emplace_back");
        assert_eq!(pop.items[0].kind, CompletionKind::Stl);

        // Snippet `dsu` appears normally, blocked in exam_mode
        let r_s = Rope::from_str("dsu");
        let p_norm = compute_completions(&r_s, 3, Language::CLike, 4, false, false).unwrap();
        assert!(p_norm.items.iter().any(|it| it.kind == CompletionKind::Snippet));
        let p_exam = compute_completions(&r_s, 3, Language::CLike, 4, true, false);
        assert!(p_exam.map_or(true, |p| !p.items.iter().any(|it| it.kind == CompletionKind::Snippet)));
    }

    #[test]
    fn pitfall_radar_catches_cp_traps() {
        assert!(detect_cp_pitfall("cout << ans << endl;", Language::CLike, false).is_some());
        assert!(detect_cp_pitfall("int x = 1 << 31;", Language::CLike, false).is_some());
        assert!(detect_cp_pitfall("long long x = 1LL << 31;", Language::CLike, false).is_none());
        assert!(detect_cp_pitfall("unordered_map<int,int> mp;", Language::CLike, false).is_some());
        assert!(detect_cp_pitfall("unordered_map<int,int,custom_hash> mp;", Language::CLike, true).is_none());
        assert!(detect_cp_pitfall("if (a = b) return;", Language::CLike, false).is_some());
        assert!(detect_cp_pitfall("if (a == b) return;", Language::CLike, false).is_none());
    }

    #[test]
    fn extracts_symbols_and_clean_leetcode_solution() {
        let src = "#include <bits/stdc++.h>\nstruct DSU {\n    int n;\n};\nclass Solution {\npublic:\n    int twoSum(vector<int>& a) {\n        dbg(a);\n        return 0;\n    }\n};\nint main() {}\n";
        let rope = Rope::from_str(src);
        let syms = extract_symbols(&rope, Language::CLike);
        assert!(syms.iter().any(|s| s.name == "DSU" && s.kind == "struct"));
        assert!(syms.iter().any(|s| s.name == "Solution" && s.kind == "class"));
        assert!(syms.iter().any(|s| s.name == "twoSum" && s.kind == "fn"));

        let lc = extract_leetcode_solution(&rope, Language::CLike).unwrap();
        assert!(lc.starts_with("class Solution"));
        assert!(!lc.contains("dbg(a)"));
        assert!(!lc.contains("int main()"));
    }

    #[test]
    fn formats_dsa_cpp_solution_cleanly_preserving_templates_and_sci_literals() {
        let messy = "\
#include <bits/stdc++.h>
using namespace std;

int main(){
ios::sync_with_stdio(false);
cin.tie(nullptr);
int n;
cin>>n;
vector<pair<int,int>> a(n);
vector<vector<int>> dp(n+1,vector<int>(n+1,-1));
const double EPS=1e-9;
for(int i=0;i<n;++i){
if(i==0||a[i].first<=a[i-1].first){
cout<<\"hello,world==1\"<<'\\n';
}else{
dp[i][0]+=1;
}
}
return 0;
}
";
        let expected = "\
#include <bits/stdc++.h>
using namespace std;

int main() {
    ios::sync_with_stdio(false);
    cin.tie(nullptr);
    int n;
    cin >> n;
    vector<pair<int, int>> a(n);
    vector<vector<int>> dp(n + 1, vector<int>(n + 1, -1));
    const double EPS = 1e-9;
    for (int i = 0; i < n; ++i) {
        if (i == 0 || a[i].first <= a[i - 1].first) {
            cout << \"hello,world==1\" << '\\n';
        } else {
            dp[i][0] += 1;
        }
    }
    return 0;
}
";
        let rope = Rope::from_str(messy);
        let formatted = format_dsa_solution(&rope, Language::CLike, 4);
        assert_eq!(formatted, expected);
        // Idempotent: formatting a second time produces identical output!
        let rope2 = Rope::from_str(&formatted);
        assert_eq!(format_dsa_solution(&rope2, Language::CLike, 4), expected);
    }

    #[test]
    fn formats_switch_case_hierarchically_including_blocks_and_nested_switches() {
        let messy = "\
int main() {
    for (int i = 0; i < n; ++i) {
        switch(gesture){
        case 'H':
            g=0;
            break;
        case 'P':
            if(flag){
                g=1;
            }
            break;
        case 'S': {
            int tmp=2;
            g=tmp;
            break;
        }
        case Direction::None:
        default:
            return -1;
        }
        switch(x){
        case 1: g=10; break;
        case 2: g=20; break;
        }
    }
}
";
        let expected = "\
int main() {
    for (int i = 0; i < n; ++i) {
        switch (gesture) {
            case 'H':
                g = 0;
                break;
            case 'P':
                if (flag) {
                    g = 1;
                }
                break;
            case 'S': {
                int tmp = 2;
                g = tmp;
                break;
            }
            case Direction::None:
            default:
                return -1;
        }
        switch (x) {
            case 1: g = 10; break;
            case 2: g = 20; break;
        }
    }
}
";
        let rope = Rope::from_str(messy);
        let formatted = format_dsa_solution(&rope, Language::CLike, 4);
        assert_eq!(formatted, expected);
        assert_eq!(
            format_dsa_solution(&Rope::from_str(&formatted), Language::CLike, 4),
            expected
        );
    }

    #[test]
    fn formats_dsa_edge_cases_init_lists_unary_digit_seps_braceless_and_ops() {
        let messy = "\
#include <bits/stdc++.h>
#define rep(i, n) \\
    for (int i = 0; i < (n); ++i)
using namespace std;

struct Node {
    int v;
    bool operator<(const Node& o) const { return v<o.v; }
    bool operator==(const Node& o) const { return v==o.v; }
};

class Solution {
public:
    int solve(vector<vector<pair<int,int>>>& adj, int n) {
        const int MOD = 1'000'000'007;
        vector<int> a = { 1, 2, 3 };
        int ans = min({ f1, p1, f2, p2 });
        adj[0].push_back({1,2});
        vector<pair<int,int>> dirs = {{1,0},{-1,0},{0,1},{0,-1}};
        int mid=(l+r)/2;
        ans=(ans+mid)%MOD;
        int x=1;
        x<<=2;
        x>>=1;
        if((a<b)+(c>d) || max(a<b, c > d))
            return -1;
        for(int i=0;i<n;++i)
            for(auto& [v,w]:adj[i])
                if(v>0)
                    ans+=w;
                else
                    ans-=w;
        function<void(int&)> f = [&](int& k) { k+=1; };
        return ans;
    }
};
";
        let expected = "\
#include <bits/stdc++.h>
#define rep(i, n) \\
    for (int i = 0; i < (n); ++i)
using namespace std;

struct Node {
    int v;
    bool operator<(const Node& o) const { return v < o.v; }
    bool operator==(const Node& o) const { return v == o.v; }
};

class Solution {
public:
    int solve(vector<vector<pair<int, int>>>& adj, int n) {
        const int MOD = 1'000'000'007;
        vector<int> a = {1, 2, 3};
        int ans = min({f1, p1, f2, p2});
        adj[0].push_back({1, 2});
        vector<pair<int, int>> dirs = {{1, 0}, {-1, 0}, {0, 1}, {0, -1}};
        int mid = (l + r) / 2;
        ans = (ans + mid) % MOD;
        int x = 1;
        x <<= 2;
        x >>= 1;
        if ((a < b) + (c > d) || max(a < b, c > d))
            return -1;
        for (int i = 0; i < n; ++i)
            for (auto& [v, w] : adj[i])
                if (v > 0)
                    ans += w;
                else
                    ans -= w;
        function<void(int&)> f = [&](int& k) { k += 1; };
        return ans;
    }
};
";
        let rope = Rope::from_str(messy);
        let formatted = format_dsa_solution(&rope, Language::CLike, 4);
        assert_eq!(formatted, expected);
        assert_eq!(
            format_dsa_solution(&Rope::from_str(&formatted), Language::CLike, 4),
            expected
        );
    }

    #[test]
    fn formats_nested_switch_allman_braces_and_rust_lifetimes() {
        let cpp = "\
for(int i=0;i<n;++i)
switch(a){
case 'H':
switch(b){
case 0:
ans+=1;
break;
}
break;
}
if(ok)
{
done();
}
";
        let cpp_exp = "\
for (int i = 0; i < n; ++i)
    switch (a) {
        case 'H':
            switch (b) {
                case 0:
                    ans += 1;
                    break;
            }
            break;
    }
if (ok)
{
    done();
}
";
        let out_cpp = format_dsa_solution(&Rope::from_str(cpp), Language::CLike, 4);
        assert_eq!(out_cpp, cpp_exp);
        assert_eq!(
            format_dsa_solution(&Rope::from_str(&out_cpp), Language::CLike, 4),
            cpp_exp
        );

        let rust = "\
fn pick<'a>(x: &'a str, g: char) -> i32 {
match g {
'H'=>0,
'P'=>1,
_=>2,
}
}
";
        let rust_exp = "\
fn pick<'a>(x: &'a str, g: char) -> i32 {
    match g {
        'H' => 0,
        'P' => 1,
        _ => 2,
    }
}
";
        let out_rust = format_dsa_solution(&Rope::from_str(rust), Language::Rust, 4);
        assert_eq!(out_rust, rust_exp);
        assert_eq!(
            format_dsa_solution(&Rope::from_str(&out_rust), Language::Rust, 4),
            rust_exp
        );
    }
}
