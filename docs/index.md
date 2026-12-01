# Documentation index

English | [中文](index.zh.md)

<a id="product-and-architecture"></a>

## Product and architecture

- [Product design and specifications](design.md) defines Loom's capabilities across all 8 views, context menus, hardware charts, management dialogs, explicit non-goals, and native `gpui-kit` UI specifications.
- [System architecture](architecture.md) defines performance and resource budgets, the progressive cold-start and anti-hang bulkhead architecture, Cargo Workspace DAG boundaries, static PAL contracts, Windows telemetry subsystems, feature-sliced UI modularization, and ecosystem reuse.

<a id="development-and-releases"></a>

## Development and releases

- [Contributing](../CONTRIBUTING.md) describes issues, performance and architecture compliance, PR review, and upstream collaboration.
- [Development guide](development.md) describes branch conventions, crate boundaries, Windows anti-hang coding rules, testing tiers, build prerequisites, and local verification checks.
- [Versioning and releases](release.md) defines the semantic versioning policy, changelog and release note conventions, Windows NSIS and portable packaging, and the release workflow.
