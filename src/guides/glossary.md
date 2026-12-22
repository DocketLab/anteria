# Glossary of patent and OPS terms

Short definitions of the terms the tools of this server use, and how each one shows up in their results.

## Documents and numbers

- **Application**: the request for a patent, filed at a patent office. It has an application number and a filing date.
- **Publication**: a document a patent office publishes for an application, such as the published application (A) or the granted patent (B). One application usually has several publications. `published_search` and `published_retrieve` work on publications.
- **Kind code**: the letter (and often digit) after a publication number that says which kind of publication it is, e.g. `EP1000000A1` (application published with search report) and `EP1000000B1` (granted patent). Each office has its own codes.
- **Priority**: an earlier application whose filing date a later one claims, within 12 months under the Paris Convention. The earliest priority date is the usual date of an invention.
- **epodoc format**: country code and number with no separators, e.g. `EP1000000`. The preferred input format of this server for a number without kind code. To name one publication stage (the A1 or the B1), use the docdb format instead: some OPS services ignore or refuse a kind code appended in epodoc (`EP1000000B1`). The tools read the format from the number when `format` is left out: dots mean docdb.
- **docdb format**: country, number and kind as separate parts, e.g. `EP.1000000.A1`. Used in family and legal data.
- **original format**: the number as the office itself writes it, e.g. `PCT/EP2020/012345`. `number_convert` converts between the three formats.
- **WO / PCT application**: an international application under the Patent Cooperation Treaty, published by WIPO with a `WO` number. It later enters national or regional phases (for example at the EPO).

## Families

- **Simple family** (DOCDB family): publications that share exactly the same priorities, so in practice the same invention filed in several countries. Its identifier is the `family_id`. `published_search` returns one hit per simple family, and `total` counts families, not publications.
- **INPADOC family** (extended family): publications linked directly or indirectly by at least one shared priority. Larger than the simple family; it is what the `family` tool returns.
- **Family member**: one publication of a family.

## Classification

- **CPC** (Cooperative Patent Classification): the classification shared by the EPO and the USPTO, about 250,000 entries. A symbol such as `H01L21/02` reads section `H`, class `H01`, subclass `H01L`, main group `H01L21/00`, subgroup `H01L21/02`.
- **IPC** (International Patent Classification): the WIPO classification the CPC extends. Its symbols look the same but have fewer subgroups.
- **Main group / subgroup**: a main group ends in `/00`; subgroups below it are indented by dots in the scheme, which give the hierarchy (the number after the slash does not).
- `cpc_search`, `cpc_title_search` and `cpc_retrieve` look up symbols; `classification_map` converts between schemes.

## Parties and content

- **Applicant**: the person or company that files the application, usually the owner. Names vary between offices and years; `applicant_variants` finds the spellings to put in a query.
- **Inventor**: the natural person who made the invention.
- **Bibliographic data** ("biblio"): title, abstract, parties, dates, numbers, classifications and citations of a publication.
- **Claims**: the numbered sentences that define the protection a patent gives. Only the independent claims stand on their own.
- **Description**: the body of the patent explaining the invention. With the claims it is the full text, from `published_fulltext`; not every office provides it.
- **Citations**: earlier documents cited against an application by the examiner (search report) or the applicant. The `citations` tool returns them.

## EPO procedure and legal status

- **EP Register**: the EPO's register of European applications, with procedural steps, events, parties and status. Read with `register_search` and `register_retrieve`.
- **Legal status / legal events**: what happened to an application or patent in each country (grant, lapse, fees paid, opposition, withdrawal), from the INPADOC legal status database. Read with `legal`.
- **Grant**: the decision that gives the patent. At the EPO it is published as a B1 or B2 document.
- **Opposition**: a challenge to a European patent at the EPO, within nine months of the grant.
- **Validation**: making a granted European patent effective in a given state, often by filing a translation.
- **Lapse**: loss of the right in a country, usually because a renewal fee was not paid.
- **Freedom to operate (FTO)**: whether a product can be made and sold without infringing others' patents in force. Requires checking claims and legal status country by country; the results of this server are a starting point, not a legal opinion.

## OPS and this server

- **OPS** (Open Patent Services): the EPO's web service this server calls.
- **CQL**: the query language of `published_search` and `register_search`, e.g. `ti=bicycle and pa=siemens`. See the CQL guide (`read_guide` 'cql', or the resource `anteria://guides/cql`).
- **Constituents**: the parts of a record a tool is asked to return, such as `biblio`, `abstract`, `claims` or `images`. Ask only for those you need.
- **Fair use / quota**: OPS limits how much data and how many searches each account may use per week and per minute. `quota_status` shows where this server stands; searches are the scarcest resource.
- **Result rest / continuation**: when a result is too long, the server returns its start and a `continuation` token; `continue_result` returns the rest without a new OPS call.
- **Portfolio**: all families of one applicant. `portfolio_stats` counts them by year, country or classification as a background job.
