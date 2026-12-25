# Vendored Dashboard Assets

These third-party frontend libraries are embedded directly into `witchgrid-cp`
via `include_bytes!` (`cp/src/dashboard.rs`) so the dashboard works on offline
and air-gapped LANs without reaching external CDNs.

| File | Upstream | Version | License |
|------|----------|---------|---------|
| `pico.min.css` | `@picocss/pico` (`https://cdn.jsdelivr.net/npm/@picocss/pico@2.1.1/css/pico.min.css`) | 2.1.1 | MIT |
| `htmx.min.js` | `htmx.org` (`https://unpkg.com/htmx.org@2.0.4/dist/htmx.min.js`) | 2.0.4 | BSD-2-Clause |
| `alpine.min.js` | `alpinejs` (`https://unpkg.com/alpinejs@3.14.3/dist/cdn.min.js`) | 3.14.3 | MIT |
