# USPTO fixtures

- `grant_us10000000b2.xml`, `associated_documents.json`: recorded USPTO Open Data Portal
  answers, from the test data of [patent-dev/uspto-odp](https://github.com/patent-dev/uspto-odp)
  (MIT licence, © 2025 Funktionslust GmbH, Wolfgang Stark, patent.dev). The patent text is USPTO
  data, in the public domain.
- `search_publication.json`: a search answer from the same repository, cut down to the fields
  `src/uspto.rs` reads.
- `application_tables.xml`: hand-written in the shape of an ICE `us-patent-application`, to test
  tables, line breaks and nested claim elements. It is not a real publication.
