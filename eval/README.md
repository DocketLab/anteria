# Blind CPC classification test

Measures how well a model classifies patent abstracts with this server's CPC tools
(`cpc_title_search`, `cpc_search`, `cpc_retrieve`), against the classifications the EPO assigned.
One abstract is too few to compare tool changes: results vary more with the model's judgement on
that abstract than with the tools. This set has 16 abstracts: the one from the first manual
tests and 15 from different technical fields, with 149 codes in all.

## Files

- `cpc_blind_set.json`: the test items. Each has an `id` (publication number), the `field` it was
  picked for, the English `title` and `abstract`, and the `cpc` codes published on the document,
  each marked `main` or `indexing` (2000-series groups and the Y section, which are tagging codes).
  OPS marks every code `I` (inventive), indexing codes included, so that flag is not used. Codes
  copied from other offices of the family (e.g. US) are included as published.
  **This file holds the answers: never let the model under test read it.**
- `score.py`: scores one or more runs (see its docstring).

The items were picked automatically: for each field, the first EP A1 application published in
2023 with an English abstract of 300-1600 characters and at least two CPC codes (A1 rather than
B1, because granted B1 documents carry no abstract). The first item is the abstract of
WO2013123543A1, used in the first manual tests.

## Running a test

1. Give each item's abstract, **and nothing else from the file**, to a classifier with no access
   to this repository or to the publication itself. With Claude Code sub-agents, use one fresh
   agent per run and a prompt like:

   > You are a patent classifier. For each abstract below, assign CPC codes the way an EPO
   > examiner would (main classifications at group/subgroup level plus relevant additional and
   > 2000-series codes), best first. Use ONLY the MCP tools cpc_title_search, cpc_search and
   > cpc_retrieve (JSON-RPC at http://127.0.0.1:8090/mcp, `Authorization: Bearer <key>`; call
   > tools/list first). Do NOT call other tools of that server, do NOT search the web, do NOT read
   > any local files, and do NOT try to find the publications. Verify every code with
   > cpc_retrieve. Return JSON: {"<item id>": ["SYMBOL", ...], ...}.

   followed by each item as `<id>: <abstract>`.
2. Save the returned JSON as a run file, e.g. `eval/runs/2026-11-23-title-search.json`.
3. `python3 eval/score.py eval/cpc_blind_set.json eval/runs/*.json`

To compare tool versions (for example with and without `cpc_title_search`), run the same set with
each configuration, ideally more than once each, since results vary between runs.

## Reading the scores

- **found**: real codes proposed exactly. The main measure.
- **same-mg**: real codes missed, but with a proposed code in the same main group (e.g. G06F11/1641
  proposed for G06F11/1629). The classifier reached the right area and chose a different subgroup.
- **main**: main (non-indexing) codes found. These classify the invention itself and matter more
  than indexing codes.
- **wrong** and **precision**: codes proposed that the EPO did not assign. Not all of them are
  mistakes (examiners do not assign every defensible code), but a classifier that proposes many
  codes will find more and be wrong more often.

Some real codes can only be found from the claims or description, not from the abstract (in the
first test, G06F11/2294 "by remote test" was never found from the abstract), so 100% is not the
target.
