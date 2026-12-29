run *args:
  cargo run --release -- {{args}}

build:
  cargo build --release

test:
  cargo nextest run

audit:
  cargo audit
