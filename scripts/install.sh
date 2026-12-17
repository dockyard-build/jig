#!/bin/sh

echo "🛠️  Building Jig..."
cargo build --release

echo "🚀 Installing globally..."
cargo install --path .

echo "✅ Jig is installed! Run it with 'jig'"