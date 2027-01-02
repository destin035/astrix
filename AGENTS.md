# Astrix

Astrix is a data center simulation tool.

## Simulation

- Model real hardware architecture, functionality, and interconnections.
- Prefer functional simulation. Model cycle-level timing and silicon microarchitecture only when necessary for correct hardware-visible behavior.
- Prefer industry standards and widely used hardware interfaces to run existing firmware, operating systems, and drivers with minimal adaptation.

## Performance

- Design for high execution efficiency, low latency, high throughput, and large-scale parallel simulation.
- Enable independently operating hardware components to execute concurrently. Share execution resources and avoid unnecessary work for idle components.
- Prefer lock-free data paths through explicit ownership and producer/consumer boundaries. Minimize data copying, allocations, synchronization, and cache-line contention.
- Trade memory for performance when justified. Preserve hardware-visible correctness and keep resource consumption scalable.
- Guide optimization with profiling and real workloads. Measure boot time, latency, throughput, CPU and memory usage, and multi-instance scalability.

## Engineering

- Astrix is in early development. Breaking changes to Astrix are allowed; do not maintain its backward compatibility or manage version numbers. Preserve the standards compliance of modeled hardware interfaces.
- Continuously refactor outdated designs as features and requirements evolve. Do not preserve obsolete structures or accumulate avoidable technical debt.
- Favor the simplest sound architecture for current requirements. Avoid premature abstractions and speculative complexity.
- Minimize third-party dependencies. Introduce them only when justified.
- Do not write automated tests. Validate functionality and performance by running Astrix in real usage scenarios.
- Do not write separate documentation. Keep the code clear and self-explanatory.

## Product

- Prioritize simple, flexible usage. Do not expose internal complexity to users.
