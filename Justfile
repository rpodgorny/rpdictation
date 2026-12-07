build:
  cargo build --release

test:
  cargo nextest run

audit:
  cargo audit
