# Astrix

Astrix is a data center simulation tool.

## Simulation

- Model real hardware architecture, functionality, and interconnections.
- Prefer functional simulation. Model cycle-level timing and silicon microarchitecture only when necessary for correct hardware-visible behavior.
- Prefer industry standards and widely used hardware interfaces to run existing firmware, operating systems, and drivers with minimal adaptation.
- Design for high execution efficiency and large-scale parallel simulation from the outset.

## Engineering

- Astrix is in early development. Breaking changes to Astrix are allowed; do not maintain its backward compatibility or manage version numbers. Preserve the standards compliance of modeled hardware interfaces.
- Guide performance improvements with profiling and measurements of real workloads. Track boot time, throughput, memory usage, and multi-instance scalability.
- Continuously refactor outdated designs as features and requirements evolve. Do not preserve obsolete structures or accumulate avoidable technical debt.
- Favor the simplest sound architecture for current requirements. Avoid premature abstractions and speculative complexity.
- Minimize third-party dependencies. Introduce them only when justified.
- Do not write automated tests. Validate functionality and performance by running Astrix in real usage scenarios.
- Do not write separate documentation. Keep the code clear and self-explanatory.

## Product

- Prioritize simple, flexible usage. Do not expose internal complexity to users.
