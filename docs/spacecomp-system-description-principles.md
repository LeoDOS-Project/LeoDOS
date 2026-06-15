# SpaceCoMP System Description Principles

This document is the working checklist for
`docs/spacecomp-system-description.tex`. Every substantive edit to that report
must satisfy these principles. When new feedback is given, first translate it
into a general principle here, then apply it to the report.

## Purpose

The report describes the system. It is not a security analysis plan, not an
assessment method, and not a recommendation document. Do not mention security
analysis, security-analysis scope, or how an analysis should be performed.

The report is for readers who do not already know LeoDOS, SpaceCoMP, SRSPP,
cFS, CCSDS, or the repository. It must teach the concepts in a natural order.

## Narrative Order

Start with the SpaceCoMP programming model. Do not start with "scope",
"boundaries", repository organization, testing machinery, or runtime mechanics.

Use the following top-level structure unless the user explicitly changes it:

1. Programming Model.
2. Interface.
3. Example.
4. System Model.
5. Protocols.
6. Implementation.

The report should first explain what SpaceCoMP is trying to do, then show how
an application uses it, then describe the system model it runs on, then explain
the protocols needed by that model, and only then map the model to code.

SpaceCoMP is one programming model. Do not split it into multiple layers.

The system model is not a list of implementation boundaries. It is the abstract
environment that SpaceCoMP assumes: a satellite mesh, ground stations, routing,
link protection, and operational actions such as application reload.

## Concept-First Writing

Explain what the concept is before explaining how the implementation handles it.
The report should describe algorithms, data structures, data model, and
interfaces. Implementation details belong after the concept is clear.

The main subject of a paragraph should usually be the application, job, role,
plan, message, route, packet, or layer being explained. Do not make the runtime,
node, simulator, CLI, decoder, or repository file the subject unless that is the
concept currently being introduced.

For SpaceCoMP, center the application and programming model. The runtime hosts
and calls application code; it is not the conceptual starting point.

Avoid manual-style prose that explains step-by-step code behaviour before the
reader understands the model.

## Terms and Definitions

Define domain-specific terms and acronyms at first meaningful use. Use
`\emph{...}` for newly introduced terms in the LaTeX document.

Define terms naturally in the narrative. Do not put a glossary at the front.
Do not overload the reader with definitions before they are needed.

Use "A \emph{job} is a ..." when first introducing a term. Do not write
"The job is ..." before the term has been introduced.

Avoid self-evident phrasing such as "abbreviated X". Prefer direct notation:
`inter-satellite links (ISLs)`.

Do not use acronyms such as SRSPP, cFS, cFE, CCSDS, LOS, AOI, UDP, or API
before they are defined.

## Scope of Content

Focus on the SpaceCoMP demo and the stack it actually uses.

Do not include wildfire in the system description.

Do not mention NOS3 unless the current SpaceCoMP demo being described actually
uses it.

Do not mention ColonyOS unless it is part of the described SpaceCoMP demo path.

WordCount may be mentioned only as an end-to-end example for the local stack. It
is not part of the SpaceCoMP model.

LeoDOS contains many protocols, but the report should describe the protocols
used by the SpaceCoMP demo. Other repository protocols are out of scope unless
the document explicitly needs them for the described stack.

Distinguish between what the local demo currently enables and what the system
model supports. For example, the demo may use unprotected local links while the
system model includes SDLS-protected data links. Do not imply that an
end-to-end workflow such as constellation-wide software update distribution is
fully implemented if only the supporting mechanisms exist.

Security mechanisms may be described as part of the system model or protocol
stack. This is not the same as discussing security analysis. Do not write about
assessment methods, recommendations, or analysis procedure.

## Interfaces and Examples

Interface sections must be written from a usage standpoint. They should explain
how an application or adjacent layer uses the interface, not merely classify
types.

Interface sections should include only the user-facing contract of that layer:
what the application, submitter, or adjacent layer directly implements, passes,
or receives. Internal derived data structures, wire headers, operation codes,
channels, and scheduling state belong in Behaviour unless the user directly
constructs or consumes them.

Examples must show the interface. They cannot be prose-only, and they cannot be
implementation structs masquerading as examples.

Use high-level code snippets to show how an application implements or calls an
interface. Keep snippets small and conceptually representative.

Examples must complete the interface interaction they introduce. If an example
defines an application type, it must also show how that type is given to the
runtime. If it constructs a request, it must also show how that request is
submitted or consumed.

Use neutral names in examples unless the domain term has already been defined
in the surrounding text. Example code should not introduce unexplained concepts
such as product names, data formats, or intermediate artifacts when the purpose
is to explain the interface itself.

When describing Rust traits, say that a type implements an interface. Do not
call trait implementations objects unless the text is specifically about
trait objects such as `dyn Trait`. Avoid vague labels such as "role
implementation" when the precise concept is "the application type implements
the SpaceCoMP interface."

Implementation structs such as payload layouts belong in the Interface or
Implementation discussion only when they are the actual interface being
described. They are not conceptual examples by themselves.

Place a code snippet immediately after the concept it illustrates. Do not
introduce a second concept and then show code for the previous one; that breaks
the reader's thread.

After introducing a trait interface, explain how the application supplies a type
that implements it before moving on to data structures or messages. For example,
after showing a role trait, explain how the application passes the constructor
to the runtime and when the trait methods are called.

Code listings should not wrap. Prefer single-line function signatures when they
fit. Do not manually split signatures such as:

```rust
async fn collect(&mut self, tx: impl Tx)
    -> Result<(), SpaceCompError>;
```

when this fits on one line:

```rust
async fn collect(&mut self, tx: impl Tx) -> Result<(), SpaceCompError>;
```

## Code References

Do not refer to repository paths, Rust type names, or command names inline in
ordinary prose unless the code interface itself is being shown.

At the end of a section, include a "Mapping to code" table. Use two columns:
concept and Rust code.

Keep mapping tables readable. Avoid wide multi-column tables that force text to
wrap.

## Visuals

Use real diagrams for the stack. Do not use ASCII art for the stack.

The stack overview should be a clean visual stack of boxes. It does not need
arrows when the point is layering.

Always inspect rendered figures and PDF pages after changing diagrams,
listings, tables, or layout-sensitive text.

## Style

Write technical documentation, not a blog post, essay, or manual.

Avoid vague filler such as "SpaceCoMP covers the stack needed to run a
SpaceCoMP job." If a sentence does not add a concrete fact, remove or rewrite
it.

Avoid lengthy lists when prose would be more readable. Use lists only when the
structure genuinely helps.

Avoid awkward or incorrect phrasing such as "currently exercise SpaceCoMP" or
"SpaceCoMP path". Use precise technical nouns.

Do not frame adjacent layers as isolated "boundaries". The document should show
how layers compose and interact.

Review beyond the sentence level. Check whether the section has a red thread,
whether the reader has enough context, and whether the order of ideas is
teachable.

## Verification

After editing the LaTeX report, rebuild the PDF.

Check the LaTeX log for warnings, overfull boxes, underfull boxes, and undefined
references.

Render and inspect affected pages. For diagrams, listings, and tables, inspect
the actual rendered PDF before considering the edit complete.
