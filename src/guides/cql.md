# CQL for published_search

How to write the `query` of `published_search`, `portfolio_stats` and `applicant_variants`.
It follows the OPS reference guide (v1.3.20, appendix 4.2 "CQL index catalogue"), plus what
this server has learned from running real queries. **The EP Register (`register_search`) has its
own CQL fields**: do not reuse this list there.

## Shape of a query

- A query is one *clause*, or clauses joined by `and`, `or`, `not` or a proximity operator.
  Parentheses group them: `(ti=battery or ti=accumulator) and pa=siemens`.
- A clause is `index relation term`, e.g. `pa=siemens` or `pd>=2020`, or a bare term such as
  `siemens`. When the index is left out, the relation must be too.
- A term with spaces goes in double quotes: `ti="electric vehicle"`.
- `not` means "and not": it joins two clauses and cannot start a query (`not pd=2010` is refused).

### Bare terms

Without an index, OPS guesses one:

| The term looks like | Index assumed |
|---|---|
| a two-letter country code (`EP`, `JP`) | `num` (any number) |
| a date in a `pd` format (`2009`, `200701`) | `pd` |
| a classification (`H01M`, `G08B25`, `H01M10/0525`) | `cl` (CPC or IPC) |
| letters and digits (`EP1000000`), or only digits | `num` |
| a capitalised word (`Siemens`) | `ia` (inventor or applicant) |
| anything else | `txt` |

So `EP and 2009 and Smith` means: a number from EP, published in 2009, with Smith as applicant
or inventor. Explicit indices are clearer and safer: prefer `pn=EP and pd=2009 and ia=smith`.

## Indices

| Index (long name) | Searches |
|---|---|
| `ti` (`title`) | the title |
| `ab` (`abstract`) | the abstract |
| `ta` (`titleandabstract`) | title or abstract |
| `txt` | title, abstract, inventor or applicant |
| `pa` (`applicant`) | applicant name |
| `in` (`inventor`) | inventor name |
| `ia` (`inventorandapplicant`) | inventor or applicant name |
| `pn` (`publicationnumber`), `spn` (epodoc only) | publication number; `pn=EP` = published by the EPO |
| `ap` (`applicationnumber`), `sap` (epodoc only) | application number |
| `pr` (`prioritynumber`), `spr` (epodoc only) | priority number; `pr=GB` = a GB priority |
| `num` | publication, application or priority number |
| `pd` (`publicationdate`) | publication date |
| `ct` (`citation`) | a cited document: `ct=EP1027777` finds the documents citing it |
| `ex`, `op`, `rf`, `oc` | cited in examination, in opposition, by the applicant, other |
| `famn` | a DOCDB simple family id |
| `cpc` | any CPC symbol; `cpci` inventive only, `cpca` additional only, `cpcc` combination sets |
| `ipc` (`ic`) | any IPC 1-8 class; `ci`, `cn`, `ai`, `an`, `a`, `c`: IPC8 core / advanced, invention / additional |
| `cl` | a CPC or IPC class |

There is no index for claims or description text: full text cannot be searched with OPS.
Titles and abstracts are searched in all their languages, not only English.

## Relations

| Relation | Example | Meaning |
|---|---|---|
| `=` | `ti=battery`, `ti="solid state battery"` | contains the word / the exact phrase |
| `all` | `ti all "green energy"` | every word, in any order |
| `any` | `ia any "John Smith"` | at least one of the words |
| `<` `<=` `>` `>=` | `pd>=2020`, `pd<18000101` | ordered values (dates) |
| `within` | `pd within "2020 2023"` | a range, both ends included; `pd="20051212 20051214"` is the same |
| `=/low` | `cpc=/low A01B` | the symbol and everything below it in the scheme |
| `=/high` | `cpc=/high A01B1/00` | the symbol and the levels above it |
| `=/same` | `cpc=/same A01B1/00` | that symbol only |

The `/low`, `/high` and `/same` qualifiers work on CPC indices only.

### Dates

`pd` accepts `yyyy`, `yyyyMM`, `yyyyMMdd`, `yyyy-MM`, `yyyy-MM-dd`, `MM/yyyy`, `dd/MM/yyyy`,
`MM.yyyy` and `dd.MM.yyyy` (years 1800-2999, with leading zeros). `pd=2020` is the whole year.
OPS has no filing-date index, and no priority-date index either: `pr` takes priority *numbers*.

## Wildcards

| Character | Matches | Example |
|---|---|---|
| `*` | any string, including none | `ti=batter*` |
| `?` | one character or none | `ti=colo?r` |
| `#` | exactly one character | `ta=synchroni#ed` (synchronized, synchronised) |

A wildcard at the start of a word (`ti=*phosphate`) works only in `ti`, `ab` and `ta`.

A word with `*` needs at least 3 other characters: `ti=abc*`, `ti=a*bc` and `ti=*abc` work,
`ti=ab*` and `ti="ab* battery"` are refused (OPS's `CLIENT.PrefixTooShort`; this server refuses
them before sending, so no search is spent).

## Proximity

Both terms must use the same index:

- `ta=green prox/distance<=3 ta=energy`: at most 3 words apart, in any order
- `ta=green prox/distance<=2/ordered=true ta=energy`: "green" before "energy"
- `ti=green prox/unit=paragraph ti=energy`: in the same paragraph (`unit=sentence` and `unit=word` also exist)
- `cpc=(C08F prox/unit=sentence (US, EP))`: C08F as allocated by both the US and EP offices

## Smart search shorthand

OPS also accepts the EPO's "smart search" shorthand:

| Shorthand | Means |
|---|---|
| `G08B25 H04L63` | `cl=G08B25 and cl=H04L63` |
| `Siemens EP 200701` | `ia=Siemens and num=EP and pd=200701` |
| `20070101:20070115` | `pd within "20070101 20070115"` |

## What results mean on this server

- **One hit per simple family.** `total` counts DOCDB simple families, not publications. A family
  with EP, US and CN members is one hit, and OPS picks which member represents it. Per-office
  counts (`... and pn=EP`, `... and pn=US`) therefore add up to more than the total.
- **`not` applies before families are collapsed.** `A not B` removes publications matching B,
  but a family whose other member does not match B is still returned. So the hits of `A not B`
  and of `A and B` can overlap.
- **At most 100 hits per page and position 2,000 overall** (`range` '1-100' ... '1901-2000').
  For more, split the query (e.g. by `pd` year), or use `portfolio_stats`, which does it for you.
- **Searches use the scarcest OPS quota**: only a few a minute for all users of this server.
  Use `count_only` to count, prefer a few pages of 100 over many narrow queries, and know that an
  identical search repeated within minutes is answered from this server's cache.
- **Applicant names come in many spellings** (`nordwindchips`, `nordwind chips`,
  `aquilon semi`). Build the `pa=... or pa=...` clause with `applicant_variants`, not by guessing.

## Examples

| Query | Finds |
|---|---|
| `ti="electric vehicle" and pa=siemens` | Siemens families with that phrase in a title |
| `cpc=H01M10/0525 and pd within "2020 2023"` | Li-ion cell families published 2020-2023 |
| `pa all "intelligence agency atomic" and pn=JP and pd>2000` | every word in an applicant name, JP publications after 2000 |
| `(ta=green prox/distance<=3 ta=energy) or (ta=renewable prox/distance<=3 ta=energy)` | either phrase-like pair |
| `ct=EP1027777` | the families citing EP1027777 |
| `pn=EP and pr=GB and pd=2024` | EP publications of 2024 with a GB priority |
| `famn=<family_id>` | the publications of one simple family (the `family_id` of a hit) |

---
Source: EPO, *OPS RESTful Web Services Reference Guide* v1.3.20 (June 2024), appendix 4.2
"CQL index catalogue", available from <https://developers.epo.org>.
