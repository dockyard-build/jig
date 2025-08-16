#!/bin/sh

echo "🛠️  Building Thunk..."
cargo build --release

echo "🚀 Installing globally..."
cargo install --path .

echo "✅ Thunk is installed! Run it with 'thunk'"