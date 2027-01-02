# History

- Legacy compatibility identity: `#yy7th`.

## Origin

- Migrated from legacy planning docs into the canonical specs taxonomy.

## Key Decisions

- Preserve the legacy spec ID `0004` and slug `mdns-and-lan-discovery` for traceability.
- Keep the original planning scope traceable while assigning long-lived requirements to `SPEC.md` and implementation/history records to companion documents.
- 2027-01-01: LAN discovery moved from browser-side seed IP `/24` scanning to local `loadlynx-devd` interface enumeration and `POST /api/v1/lan/scan`; the browser no longer asks for a seed IP.

## Documentation Model

`SPEC.md` is the active topic contract. Historical rationale, evolution notes, and records moved out of the topic contract are kept here.
