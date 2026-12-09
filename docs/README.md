# Conn Docs

Mintlify documentation site for the Conn monorepo (Conn Server, Conn Desktop GPUI, Conn iPhone, and shared Rust core).

## Structure

- `docs.json`: Mintlify theme, branding, and navigation (`Documentation`, `Flows`, `Reference`)
- `style.css`, `flow.css`, `flow.js`: Visual styling (matching Orbit's editorial typography and palette) and interactive sequence diagram renderer
- `flows/**/*.mmd`: Source Mermaid sequence diagrams with `%%>` per-step explanations
- `flows/build.py`: Generates `flows-data.js` from every `<div className="flow-at" data-chart="..."></div>` placement

## Local preview & validation

After editing any `.mmd` flow chart or chart placement, regenerate `flows-data.js`:

```bash
python3 docs/flows/build.py
```

Preview locally from `docs/`:

```bash
cd docs
npx mint dev --port 5204
```

Validate content and internal links:

```bash
cd docs
npx mint validate
npx mint broken-links
```
