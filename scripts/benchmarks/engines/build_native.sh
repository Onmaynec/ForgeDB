#!/usr/bin/env bash
# Standalone reference engines, Linux / C++20. No system libraries installed.
set -euo pipefail
src="$(cd "$(dirname "$0")" && pwd)"
out="${1:-target/engine-native}"
mkdir -p "$out"
cd "$out"
checkout() {
    if [[ ! -d "$1" ]]; then
        git clone --quiet --depth 1 --branch "$3" "https://github.com/$2.git" "$1"
    fi
    [[ "$(git -C "$1" rev-parse HEAD)" == "$4" ]] || { echo "unexpected $1 revision" >&2; exit 1; }
    git -C "$1" diff --quiet HEAD --
}
checkout level google/leveldb 1.23 99b3c03b3284f5886f9ef9a4ef703d57373e61be
checkout lmdb LMDB/lmdb LMDB_1.0.2 c279e0477c713076893e8c2b1a6337e421c15867
checkout rocks meta/rocksdb v11.14.0 3f56cbf410d680da46af16e6f19ab10da52be2f5
make -C lmdb/libraries/liblmdb liblmdb.a
cmake -S level -B level-build -DLEVELDB_BUILD_TESTS=OFF -DLEVELDB_BUILD_BENCHMARKS=OFF -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5
cmake --build level-build -j "${JOBS:-2}" --target leveldb
cmake -S rocks -B rocks-build -DCMAKE_BUILD_TYPE=Release -DWITH_TESTS=OFF -DWITH_BENCHMARK_TOOLS=OFF -DWITH_TOOLS=OFF -DWITH_CORE_TOOLS=OFF -DROCKSDB_BUILD_SHARED=OFF -DFAIL_ON_WARNINGS=OFF -DPORTABLE=ON -DWITH_GFLAGS=OFF -DCMAKE_POLICY_VERSION_MINIMUM=3.5
cmake --build rocks-build -j "${JOBS:-2}" --target rocksdb
"${CXX:-c++}" -std=c++20 -O3 -DNDEBUG -pthread -Irocks/include -Ilevel/include -Ilmdb/libraries/liblmdb \
    "$src/native.cpp" rocks-build/librocksdb.a level-build/libleveldb.a lmdb/libraries/liblmdb/liblmdb.a -ldl -o native
