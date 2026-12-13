// Reference drivers for benchmark_matrix.py. No linkage to ForgeDB.
#include <algorithm>
#include <array>
#include <barrier>
#include <bit>
#include <chrono>
#include <future>
#include <iostream>
#include <leveldb/cache.h>
#include <leveldb/db.h>
#include <leveldb/write_batch.h>
#include <lmdb.h>
#include <memory>
#include <rocksdb/cache.h>
#include <rocksdb/db.h>
#include <rocksdb/table.h>
#include <stdexcept>
#include <string_view>
using namespace std;
using U = uint64_t;
using Clock = chrono::steady_clock;
U ns(Clock::time_point t) {
  return chrono::duration_cast<chrono::nanoseconds>(Clock::now() - t).count();
}
string key(U i) {
  string s(8, 0);
  for (int j = 7; j >= 0; --j) {
    s[j] = char(i & 255);
    i >>= 8;
  }
  return s;
}
string record(U i, U rev) { return key(i) + key(rev) + string(1000, 0x5a); }
U check(U i, string_view k, string_view v) {
  if (k != key(i) || v.size() != 1016 || v.substr(0, 8) != k ||
      !all_of(v.begin() + 16, v.end(), [](char c) { return c == 0x5a; }))
    throw runtime_error("invalid row");
  U rev = 0;
  for (unsigned char c : v.substr(8, 8))
    rev = (rev << 8) | c;
  return rev;
}
template <class S> void ok(S status) {
  if (!status.ok())
    throw runtime_error(status.ToString());
}
void ok(int code) {
  if (code)
    throw runtime_error(mdb_strerror(code));
}
constexpr size_t cache_bytes = 16 << 20;
template <class DB, class WriteBatch, class WriteOptions, class ReadOptions>
struct Lsm {
  unique_ptr<leveldb::Cache> cache;
  unique_ptr<DB> db;
  Lsm(const string &path, bool create, U) {
    DB *ptr = nullptr;
    if constexpr (is_same_v<DB, leveldb::DB>) {
      leveldb::Options o;
      o.create_if_missing = create;
      o.compression = leveldb::kNoCompression;
      o.write_buffer_size = 4 << 20;
      cache.reset(leveldb::NewLRUCache(cache_bytes));
      o.block_cache = cache.get();
      ok(DB::Open(o, path, &ptr));
      db.reset(ptr);
    } else {
      rocksdb::Options o;
      o.create_if_missing = create;
      o.compression = rocksdb::kNoCompression;
      o.write_buffer_size = 4 << 20;
      o.max_background_jobs = 2;
      rocksdb::BlockBasedTableOptions table;
      table.block_cache = rocksdb::NewLRUCache(cache_bytes);
      o.table_factory.reset(rocksdb::NewBlockBasedTableFactory(table));
      ok(DB::Open(o, path, &db));
    }
  }
  void write(U first, U n, U rev) {
    WriteBatch b;
    for (U i = first; i < first + n; ++i) {
      if constexpr (is_same_v<DB, leveldb::DB>)
        b.Put(key(i), record(i, rev));
      else
        ok(b.Put(key(i), record(i, rev)));
    }
    WriteOptions o;
    o.sync = true;
    ok(db->Write(o, &b));
  }
  U read(U i) {
    string v;
    ReadOptions o;
    o.verify_checksums = true;
    ok(db->Get(o, key(i), &v));
    return check(i, key(i), v);
  }
  void range(U first, U n) {
    ReadOptions o;
    o.verify_checksums = true;
    unique_ptr<remove_pointer_t<decltype(db->NewIterator(o))>> it(
        db->NewIterator(o));
    it->Seek(key(first));
    for (U i = first; i < first + n; ++i) {
      if (!it->Valid())
        throw runtime_error("short scan");
      auto k = it->key(), v = it->value();
      check(i, {k.data(), k.size()}, {v.data(), v.size()});
      it->Next();
    }
    ok(it->status());
  }
};
struct Mdb {
  unique_ptr<MDB_env, decltype(&mdb_env_close)> env{nullptr, mdb_env_close};
  MDB_dbi table{};
  using Tx = unique_ptr<MDB_txn, decltype(&mdb_txn_abort)>;
  Tx begin(bool read) {
    MDB_txn *t = nullptr;
    ok(mdb_txn_begin(env.get(), nullptr, read ? MDB_RDONLY : 0, &t));
    return Tx(t, mdb_txn_abort);
  }
  Mdb(const string &path, bool, U rows) {
    MDB_env *p = nullptr;
    ok(mdb_env_create(&p));
    env.reset(p);
    ok(mdb_env_set_mapsize(p, (rows * 4096) + (1ull << 30)));
    ok(mdb_env_set_maxreaders(p, 512));
    ok(mdb_env_open(p, path.c_str(), MDB_NOTLS, 0600));
    auto t = begin(false);
    ok(mdb_dbi_open(t.get(), nullptr, 0, &table));
    ok(mdb_txn_commit(t.release()));
  }
  void write(U first, U n, U rev) {
    auto t = begin(false);
    for (U i = first; i < first + n; ++i) {
      auto k = key(i), v = record(i, rev);
      MDB_val a{k.size(), k.data()}, b{v.size(), v.data()};
      ok(mdb_put(t.get(), table, &a, &b, 0));
    }
    ok(mdb_txn_commit(t.release()));
  }
  static string_view view(MDB_val v) {
    return {static_cast<const char *>(v.mv_data), v.mv_size};
  }
  U read(U i) {
    auto t = begin(true);
    auto k = key(i);
    MDB_val a{k.size(), k.data()}, b{};
    ok(mdb_get(t.get(), table, &a, &b));
    return check(i, k, view(b));
  }
  void range(U first, U n) {
    auto t = begin(true);
    MDB_cursor *raw = nullptr;
    ok(mdb_cursor_open(t.get(), table, &raw));
    unique_ptr<MDB_cursor, decltype(&mdb_cursor_close)> cursor(
        raw, mdb_cursor_close);
    auto k = key(first);
    MDB_val a{k.size(), k.data()}, b{};
    for (U i = first; i < first + n; ++i) {
      ok(mdb_cursor_get(raw, &a, &b, i == first ? MDB_SET_RANGE : MDB_NEXT));
      check(i, view(a), view(b));
    }
  }
};
// Deterministic SplitMix64 stream and upper-bound histogram from suite.rs.
U mix(U x) {
  x += 0x9e3779b97f4a7c15ull;
  x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ull;
  x = (x ^ (x >> 27)) * 0x94d049bb133111ebull;
  return x ^ (x >> 31);
}
struct Stats {
  array<U, 4096> bins{};
  U ops = 0, reads = 0, writes = 0;
  void add(U t) {
    int shift = max(0, int(bit_width(t)) - 7);
    bins[shift * 64 + (t >> shift)]++;
    ops++;
  }
  U percentile(U p) {
    U rank = (ops * p + 999) / 1000;
    for (U i = 0; i < bins.size(); ++i) {
      if (bins[i] >= rank)
        return i < 128 ? i : ((i % 64 + 65) << (i / 64 - 1)) - 1;
      rank -= bins[i];
    }
    return 0;
  }
};
void handshake() {
  string line;
  if (!getline(cin, line))
    throw runtime_error("controller disconnected");
}
template <class Engine> void run(char **a) {
  U rows = stoull(a[4]), threads = stoull(a[6]), ops = stoull(a[7]),
    seconds = stoull(a[8]);
  string kind = a[5];
  if (!rows || !ops || !threads || threads > 256 ||
      (kind == "load" &&
       (seconds || threads != 1 || ops != (rows + 511) / 512)))
    throw runtime_error("invalid config");
  Engine db(a[3], kind == "load", rows);
  if (string(a[9]) == "warm") {
    db.range(0, rows);
    for (U j = 0; j < min<U>(rows, 2048); j++)
      db.read(mix(2 * j + 1) % rows);
  }
  cout << "READY" << endl;
  handshake();
  barrier gate(threads);
  vector<future<Stats>> workers;
  Stats total;
  auto start = Clock::now();
  for (U tid = 0; tid < threads; tid++)
    workers.push_back(async(launch::async, [&, tid] {
      Stats s;
      gate.arrive_and_wait();
      for (U j = tid; seconds ? ns(start) < seconds * 1000000000 : j < ops;
           j += threads) {
        U coin = mix(2 * j) % 100, h = mix(2 * j + 1),
          i = kind == "D" ? rows - 1 - h % max<U>(rows / 20, 1) : h % rows;
        auto t = Clock::now();
        if (kind == "load") {
          auto n = min<U>(512, rows - j * 512);
          db.write(j * 512, n, 0);
          s.writes += n;
        } else if (kind == "scan") {
          db.range(0, rows);
          s.reads += rows;
        } else if (kind == "E" && coin >= 5) {
          auto n = min<U>(16, rows - i);
          db.range(i, n);
          s.reads += n;
        } else if (kind == "F" && coin < 50) {
          db.write(i, 1, db.read(i) + 1);
          s.reads++;
          s.writes++;
        } else if (kind == "write" || (kind == "A" && coin < 50) ||
                   ((kind == "B" || kind == "D" || kind == "E") && coin < 5)) {
          db.write(i, 1, j + 1);
          s.writes++;
        } else if (kind == "A" || kind == "B" || kind == "C" || kind == "D" ||
                   kind == "F") {
          db.read(i);
          s.reads++;
        } else
          throw runtime_error("invalid case");
        s.add(ns(t));
      }
      return s;
    }));
  for (auto &worker : workers) {
    auto s = worker.get();
    total.ops += s.ops;
    total.reads += s.reads;
    total.writes += s.writes;
    for (size_t j = 0; j < s.bins.size(); j++)
      total.bins[j] += s.bins[j];
  }
  auto elapsed = ns(start);
  cout << "{\"ops\":" << total.ops << ",\"ns\":" << elapsed
       << ",\"p50_ns\":" << total.percentile(500)
       << ",\"p95_ns\":" << total.percentile(950)
       << ",\"p99_ns\":" << total.percentile(990)
       << ",\"p999_ns\":" << total.percentile(999)
       << ",\"read_rows\":" << total.reads << ",\"write_rows\":" << total.writes
       << "}" << endl;
  handshake();
}
int main(int argc, char **argv) {
  try {
    if (argc != 10 || string(argv[1]) != "suite")
      throw runtime_error("use benchmark_matrix.py");
    string engine = argv[2];
    if (engine == "rocks")
      run<Lsm<rocksdb::DB, rocksdb::WriteBatch, rocksdb::WriteOptions,
              rocksdb::ReadOptions>>(argv);
    else if (engine == "leveldb")
      run<Lsm<leveldb::DB, leveldb::WriteBatch, leveldb::WriteOptions,
              leveldb::ReadOptions>>(argv);
    else if (engine == "lmdb")
      run<Mdb>(argv);
    else
      throw runtime_error("unsupported engine");
  } catch (const exception &e) {
    cerr << e.what() << endl;
    return 1;
  }
}
