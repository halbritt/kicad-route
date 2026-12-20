// One minimum per component. Each warp finds one source's nearest
// external terminal, then competes on (cost, source rank, target rank).
// The order is independent of warp scheduling.
#include <cuda_runtime.h>
#include <cstdint>
#include <numeric>

// Every device call completes its private stream before handing control
// back to the router. Reuse that stream and its largest buffer only on
// the same worker and within the same solve. Bare calls release at once.
namespace {
struct Workspace {
    cudaStream_t stream;
    void *buffer;
    size_t capacity;
    unsigned depth;
    int device;

    cudaError_t release() {
        if (!stream) return cudaSuccess;
        int current = device;
        auto status = cudaGetDevice(&current);
        const bool change = status == cudaSuccess && current != device;
        if (change) status = cudaSetDevice(device);
        auto freed = buffer ? cudaFree(buffer) : cudaSuccess;
        auto closed = cudaStreamDestroy(stream);
        buffer = nullptr;
        capacity = 0;
        stream = nullptr;
        if (change) {
            auto restored = cudaSetDevice(current);
            if (status == cudaSuccess) status = restored;
        }
        if (status == cudaSuccess) status = freed;
        return status == cudaSuccess ? closed : status;
    }

    template<class T>
    cudaError_t reserve(T **output, size_t bytes) {
        int id;
        auto status = cudaGetDevice(&id);
        if (status != cudaSuccess) return status;
        if (stream && device != id) return cudaErrorInvalidDevice;
        if (!stream) {
            cudaStream_t fresh = nullptr;
            status = cudaStreamCreateWithFlags(&fresh, cudaStreamNonBlocking);
            if (status != cudaSuccess) return status;
            device = id;
            stream = fresh;
        }
        if (capacity < bytes) {
            if (buffer) {
                status = cudaFree(buffer);
                buffer = nullptr;
                capacity = 0;
                if (status != cudaSuccess) return status;
            }
            void *allocation = nullptr;
            status = cudaMalloc(&allocation, bytes);
            if (status != cudaSuccess) return status;
            buffer = allocation;
            capacity = bytes;
        }
        *output = static_cast<T*>(buffer);
        return cudaSuccess;
    }

    cudaError_t finish(cudaError_t status) {
        if (stream) {
            auto sync = cudaStreamSynchronize(stream);
            if (status == cudaSuccess) status = sync;
        }
        if (status == cudaSuccess && depth) return status;
        auto released = release();
        return status == cudaSuccess ? released : status;
    }
};

thread_local Workspace workspace{};
}

extern "C" void route_begin_workspace() {
    ++workspace.depth;
}

extern "C" int route_end_workspace() {
    if (!workspace.depth) return cudaErrorInvalidValue;
    return --workspace.depth ? cudaSuccess : workspace.release();
}

struct alignas(16) Terminal {
    int x, y;
    unsigned group, layers;
};
static_assert(sizeof(Terminal) == 16 && alignof(Terminal) == 16);
static_assert(sizeof(unsigned long long) == 8);

static __global__ void nearest(const Terminal *points, unsigned n, unsigned grid,
                               unsigned groups, unsigned long long *minima) {
    const unsigned i = (blockIdx.x * blockDim.x + threadIdx.x) / 32;
    if (i >= n) return;
    const unsigned lane = threadIdx.x % 32;
    const Terminal p = points[i];
    // Rust sorts by (x, y, group, layers). If every x is equal, y is
    // monotone too. Either coordinate gap is a lower bound on total cost.
    const bool by_y = points[0].x == points[n - 1].x;
    const bool coincident = by_y && points[0].y == points[n - 1].y;
    unsigned long long best = ~0ull;
    if (p.group >= groups) return;
    if (coincident) {
        // Only layer penalties and ties remain. With increasing indices
        // no later point can beat a zero-cost match from this batch.
        for (unsigned start = 0; start < n; start += 32) {
            const unsigned j = start + lane;
            const Terminal q = j < n ? points[j] : p;
            if (q.group != p.group) {
                const unsigned cost = (p.layers & q.layers) == 0 ? grid : 0;
                best = min(best, (static_cast<unsigned long long>(cost) << 32) | j);
            }
            if (__any_sync(0xffffffffu, (best >> 32) == 0)) break;
        }
    } else {
        // Each half warp walks outwards from i. Stop only when BOTH
        // sides are beyond the best cost. Equality can improve the tie.
        unsigned limit = ~0u;
        // Share one warp reduction across adjacent groups of 16 offsets.
        // The nearer group on each side bounds all farther candidates.
        constexpr unsigned chunks = 8;
        for (unsigned k = 1; k < n; k += 16 * chunks) {
            bool done = false;
            #pragma unroll
            for (unsigned chunk = 0; chunk < chunks; ++chunk) {
                const unsigned offset = k + chunk * 16 + lane % 16;
                // Unsigned underflow on the left produces an invalid index.
                const unsigned j = lane < 16 ? i - offset : i + offset;
                const Terminal q = j < n ? points[j] : p;
                const unsigned dx = abs(p.x - q.x), dy = abs(p.y - q.y);
                if (chunk == 0 && !__any_sync(0xffffffffu, j < n && (by_y ? dy : dx) <= limit)) {
                    done = true;
                    break;
                }
                if (q.group != p.group) {
                    const unsigned cost = max(dx, dy) + min(dx, dy) / 2
                                          + ((p.layers & q.layers) == 0 ? grid : 0);
                    best = min(best, (static_cast<unsigned long long>(cost) << 32) | j);
                }
            }
            if (done) break;
            limit = __reduce_min_sync(0xffffffffu, static_cast<unsigned>(best >> 32));
        }
    }
    for (int delta = 16; delta; delta >>= 1) {
        best = min(best, __shfl_down_sync(0xffffffffu, best, delta));
    }
    // Each component has one terminal per coordinate. Within a component
    // the sorted source index therefore breaks ties by (x, y), followed
    // by the target index. Both ranks fit in the low 32 bits.
    if (lane == 0 && best != ~0ull)
        atomicMin(minima + p.group, best | (static_cast<unsigned long long>(i) << 16));
}

// The caller supplies checked, nonempty arrays. Each portfolio arm owns
// its stream and uses one buffer for the input and component minima.
extern "C" int route_nearest_groups(const Terminal *host, unsigned n, unsigned grid,
                                    unsigned groups, unsigned long long *output) {
    Terminal *points = nullptr;
    auto status = workspace.reserve(&points, n * sizeof(Terminal) + groups * sizeof(unsigned long long));
    const auto stream = workspace.stream;
    if (status == cudaSuccess) {
        unsigned long long *minima = reinterpret_cast<unsigned long long *>(points + n);
        status = cudaMemcpyAsync(points, host, n * sizeof(Terminal), cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess)
            status = cudaMemsetAsync(minima, 0xff, groups * sizeof(*minima), stream);
        if (status == cudaSuccess) {
            nearest<<<(n + 7) / 8, 256, 0, stream>>>(points, n, grid, groups, minima);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess)
            status = cudaMemcpyAsync(output, minima, groups * sizeof(*minima),
                                     cudaMemcpyDeviceToHost, stream);
    }
    return workspace.finish(status);
}

extern "C" int route_warm() {
    return cudaFree(nullptr);
}

// Consecutive copper items often occupy the same small area. Keep their
// input order, with one bounding box per group of eight warp loads.
static constexpr unsigned contact_groups = 8;
static constexpr unsigned contact_tile = 32 * contact_groups;

static __global__ void contact_bounds(const int4 *boxes, unsigned n, int4 *bounds) {
    const unsigned tile = (blockIdx.x * blockDim.x + threadIdx.x) / 32;
    const unsigned lane = threadIdx.x % 32;
    const unsigned start = tile * contact_tile;
    if (start >= n) return;
    // Repeating the last box leaves the final partial tile's union intact.
    int4 b = boxes[min(start + lane, n - 1)];
    #pragma unroll
    for (unsigned k = 1; k < contact_groups; ++k) {
        const int4 c = boxes[min(start + 32 * k + lane, n - 1)];
        b.x = min(b.x, c.x);
        b.y = min(b.y, c.y);
        b.z = max(b.z, c.z);
        b.w = max(b.w, c.w);
    }
    b.x = __reduce_min_sync(0xffffffffu, b.x);
    b.y = __reduce_min_sync(0xffffffffu, b.y);
    b.z = __reduce_max_sync(0xffffffffu, b.z);
    b.w = __reduce_max_sync(0xffffffffu, b.w);
    if (!lane) bounds[tile] = b;
}

static __device__ bool overlaps(int4 a, int4 b) {
    return a.x <= b.z && b.x <= a.z && a.y <= b.w && b.y <= a.w;
}

// Each warp ranks up to 31 overlapping copper boxes for one query.
// Dense rows are marked for scalar processing. Ties stay in copper order.
static __global__ void contacts(const int4 *boxes, unsigned n, unsigned short *out,
                                const int4 *bounds, unsigned tiles) {
    const unsigned i = (blockIdx.x * blockDim.x + threadIdx.x) / 32;
    const unsigned lane = threadIdx.x % 32;
    if (i >= n) return;
    const int4 a = boxes[i];
    auto *row = out + i * 32;
    row[lane] = 0;
    __syncwarp();
    unsigned count = 0;
    for (unsigned base = 0; base < tiles && count < 32; base += 32) {
        const unsigned tile = base + lane;
        const int4 box = bounds[min(tile, tiles - 1)];
        unsigned pending = __ballot_sync(0xffffffffu, tile < tiles && overlaps(a, box));
        // Visit possible tiles in increasing order, then rank hits within
        // the tile. Only disjoint tiles can be skipped.
        while (pending && count < 32) {
            const unsigned start = (base + __ffs(pending) - 1) * contact_tile;
            pending &= pending - 1;
            unsigned hits[contact_groups];
            unsigned combined = 0;
            #pragma unroll
            for (unsigned k = 0; k < contact_groups; ++k) {
                const unsigned j = start + 32 * k + lane;
                const int4 b = boxes[min(j, n - 1)];
                hits[k] = __ballot_sync(0xffffffffu, j < n && j != i && overlaps(a, b));
                combined |= hits[k];
            }
            if (!combined) continue;
            #pragma unroll
            for (unsigned k = 0; k < contact_groups; ++k) {
                const unsigned word = hits[k];
                if (!word) continue;
                const unsigned pos = count + __popc(word & ((1u << lane) - 1u));
                if ((word & (1u << lane)) && pos < 31)
                    row[1 + pos] = start + 32 * k + lane;
                count += __popc(word);
            }
        }
    }
    if (lane == 0) row[0] = count;
}

extern "C" int route_contacts(const int32_t *host, unsigned n, unsigned short *out) {
    if (!n || n > 65535) return cudaErrorInvalidValue;
    const unsigned bytes = 32 * n * sizeof(unsigned short);
    const unsigned tiles = (n + contact_tile - 1) / contact_tile;
    int4 *boxes = nullptr;
    auto status = workspace.reserve(&boxes, (n + tiles) * sizeof(int4) + bytes);
    const auto stream = workspace.stream;
    if (status == cudaSuccess) {
        auto *words = reinterpret_cast<unsigned short*>(boxes + n + tiles);
        status = cudaMemcpyAsync(boxes, host, n * sizeof(int4), cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess) {
            contact_bounds<<<(tiles + 7) / 8, 256, 0, stream>>>(boxes, n, boxes + n);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess) {
            contacts<<<(n + 7) / 8, 256, 0, stream>>>(boxes, n, words, boxes + n, tiles);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess)
            status = cudaMemcpyAsync(out, words, bytes, cudaMemcpyDeviceToHost, stream);
    }
    return workspace.finish(status);
}

// Grow a forest over components containing one or more layer-constrained
// contacts. Source indices follow (component, pin), destination ranks
// follow (pin, component). Unreachable sites sort after every real edge.
struct ForestPin {
    int x, y;
    unsigned layers, rank;
};
static_assert(sizeof(ForestPin) == 16 && sizeof(uint2) == 8);

struct Choice {
    unsigned long long distance;
    unsigned origin, dest;

    static __device__ constexpr Choice unreachable(unsigned rank) {
        return {~0ull, ~0u, rank};
    }
    __device__ bool active() const { return dest != ~0u; }
    __device__ uint2 edge() const { return make_uint2(dest, origin); }
};

static __device__ __forceinline__ Choice least(Choice a, Choice b) {
    if (b.distance != a.distance) return b.distance < a.distance ? b : a;
    if (b.origin != a.origin) return b.origin < a.origin ? b : a;
    return b.dest < a.dest ? b : a;
}

static __device__ __forceinline__ Choice warp_min(Choice best) {
    // Ampere reduces unsigned 32-bit words in one instruction. Select
    // the tuple in order, masking out lanes that lost an earlier tie.
    // The all-ones distance and origin still select the first remaining
    // destination when the forest starts a disconnected component.
    const unsigned high = best.distance >> 32;
    const unsigned lo = best.distance;
    const unsigned hi_min = __reduce_min_sync(~0u, high);
    const unsigned lo_min = __reduce_min_sync(~0u, high == hi_min ? lo : ~0u);
    const unsigned long long dist = (static_cast<unsigned long long>(hi_min) << 32) | lo_min;
    const unsigned source = __reduce_min_sync(~0u, best.distance == dist ? best.origin : ~0u);
    const unsigned dest = __reduce_min_sync(~0u,
        best.distance == dist && best.origin == source ? best.dest : ~0u);
    return {dist, source, dest};
}

// All incoming edges to a site share its destination rank.
static __device__ __forceinline__ Choice relax(Choice c, ForestPin pin,
                                                ForestPin source, unsigned index) {
    if (c.active() && (pin.layers & source.layers)) {
        // Coordinates are within +/- 100,000,000 nm.
        const long long dx = pin.x - source.x, dy = pin.y - source.y;
        const auto dist = static_cast<unsigned long long>(dx * dx + dy * dy);
        if (dist < c.distance || (dist == c.distance && index < c.origin)) {
            c.distance = dist;
            c.origin = index;
        }
    }
    return c;
}

// On a common grid of pitch p, distinct squared distances differ by
// at least p^2. Dropping 25 low bits preserves every comparison and tie
// when p^2 >= 2^25. The resulting cost fits below the unreachable value
// even at opposite corners of the coordinate range checked by Rust.
constexpr unsigned grid_shift = 25;
static_assert((2ull * 200000000 * 200000000 >> grid_shift) < ~0u);

// Up to 8192 source pins fit in 14 bits with a spare code for a restart.
// The low 18 bits carry the destination rank. Reserve the all-ones key
// for a removed site, distinct from every unreachable active site.
struct GridChoice {
    unsigned long long key;
    static constexpr unsigned bits = 18;
    static constexpr unsigned mask = (1u << bits) - 1;

    static __device__ constexpr GridChoice unreachable(unsigned rank) {
        return {(~0ull << bits) | rank};
    }
    __device__ bool active() const { return key != ~0ull; }
    __device__ uint2 edge() const {
        const unsigned from = unsigned(key) >> bits;
        return make_uint2(key & mask, from == (~0u >> bits) ? ~0u : from);
    }
};

static bool fits_grid(const ForestPin *pins, unsigned n, unsigned first) {
    unsigned pitch = 0;
    for (unsigned i = 1; i < n; ++i) {
        // The root is removed before the first reduction.
        if (i >= first && pins[i].rank >= GridChoice::mask) return false;
        pitch = std::gcd(pitch, pins[i].x - pins[0].x);
        pitch = std::gcd(pitch, pins[i].y - pins[0].y);
        if (pitch && 1ull * pitch * pitch < (1ull << grid_shift)) return false;
    }
    return true;
}

static __device__ __forceinline__ GridChoice least(GridChoice a, GridChoice b) {
    return {min(a.key, b.key)};
}

static __device__ __forceinline__ GridChoice warp_min(GridChoice best) {
    const unsigned d = best.key >> 32;
    const unsigned cost = __reduce_min_sync(~0u, d);
    const unsigned pair = __reduce_min_sync(~0u, d == cost ? unsigned(best.key) : ~0u);
    return {(static_cast<unsigned long long>(cost) << 32) | pair};
}

static __device__ __forceinline__ GridChoice relax(GridChoice c, ForestPin pin,
                                                   ForestPin source, unsigned index) {
    if (c.active() && (pin.layers & source.layers)) {
        const long long dx = pin.x - source.x, dy = pin.y - source.y;
        const auto cost = static_cast<unsigned long long>(dx * dx + dy * dy) >> grid_shift;
        const unsigned pair = (index << GridChoice::bits) | (c.key & GridChoice::mask);
        c.key = min(c.key, (cost << 32) | pair);
    }
    return c;
}

// When only the first component has multiple pins, the other destinations
// are independent until the next choice. Give each a warp to find its best
// source in the first component. Leave the last source for Prim's first
// update so slot zero represents the root in both single-pin layouts.
constexpr unsigned seed_warps = 8;
static __global__ void initial_sources(const ForestPin *pins, unsigned *origins,
                                      unsigned groups, unsigned skip) {
    const unsigned j = 1 + blockIdx.x * seed_warps + threadIdx.x / 32;
    if (j >= groups) return;
    const ForestPin dest = pins[skip + j];
    Choice c{~0ull, ~0u, j};
    for (unsigned i = threadIdx.x % 32; i < skip; i += 32)
        c = relax(c, dest, pins[i], i);
    c = warp_min(c);
    if (threadIdx.x % 32 == 0) origins[j] = c.origin;
}

// One synchronized block per independent forest. A thread owns up to
// N destinations and only updates them from the latest selected group.
constexpr unsigned forest_threads = 1024;
static_assert(forest_threads / 32 == 32);
template<unsigned N, bool SingleTail, class Candidate>
static __global__ void __launch_bounds__(forest_threads)
prim(const ForestPin *pins, const unsigned *offsets, unsigned n, unsigned groups,
     unsigned steps, uint2 *order) {
    constexpr auto none = Candidate::unreachable(~0u);
    __shared__ Candidate group[forest_threads / 32];
    __shared__ uint2 range;
    const unsigned tid = threadIdx.x;
    // Slot j > 0 has destination rank j and flat source index skip + j
    // in the single-pin tail. Preserve flat indices for all source ties.
    const unsigned skip = SingleTail ? n - groups : 0;
    Candidate choices[N];
    ForestPin sites[N];

    #pragma unroll
    for (unsigned k = 0; k < N; ++k) {
        const unsigned j = tid + k * forest_threads;
        sites[k] = pins[min(skip + j, n - 1)];
        choices[k] = none;
        if (skip + j < n) choices[k] = Candidate::unreachable(sites[k].rank);
        if constexpr (SingleTail) {
            if (skip && j && j < groups) {
                const unsigned i = offsets[j];
                if (i != ~0u) choices[k] = relax(choices[k], sites[k], pins[i], i);
            }
        }
    }
    if (tid == 0) {
        order[0] = make_uint2(0, ~0u);
        range = make_uint2(0, SingleTail ? 1u : offsets[1]);
    }
    for (unsigned step = 1; step < steps; ++step) {
        __syncthreads();
        const auto src = range;
        auto best = none;
        #pragma unroll
        for (unsigned k = 0; k < N; ++k) {
            auto c = choices[k];
            const auto p = sites[k];
            const unsigned j = tid + k * forest_threads;
            if constexpr (SingleTail) {
                const unsigned i = skip + src.x;
                c = j == src.x ? none : relax(c, p, pins[i], i);
            } else {
                if (j >= src.x && j < src.y) c = none;
                if (c.active()) {
                    for (unsigned index = src.x; index < src.y; ++index)
                        c = relax(c, p, pins[index], index);
                }
            }
            choices[k] = c;
            best = least(best, c);
        }
        best = warp_min(best);
        if (tid % 32 == 0) group[tid / 32] = best;
        __syncthreads();
        if (tid < 32) {
            best = warp_min(group[tid]);
            if (tid == 0) {
                const auto edge = best.edge();
                order[step] = edge;
                if constexpr (SingleTail) {
                    range = make_uint2(edge.x, edge.x + 1);
                } else {
                    const unsigned g = edge.x % groups;
                    range = make_uint2(offsets[g], offsets[g + 1]);
                }
            }
        }
    }
}

extern "C" int route_forest(const ForestPin *host, const uint32_t *starts,
                            unsigned n, unsigned groups, unsigned steps, uint32_t *output) {
    if (!n || n > 8192 || !steps || steps > groups || groups > n || !starts)
        return cudaErrorInvalidValue;
    // Rust supplies nonempty groups, so the remaining pin count proves
    // that every group after the first is a singleton. Small roots use
    // the grouped path to avoid a second kernel launch.
    const bool seed = steps > 1 && starts[1] >= 64 && starts[1] == n - groups + 1;
    const bool single_tail = groups == n || seed;
    const unsigned count = single_tail ? groups : n;
    uint2 *order = nullptr;
    const unsigned bytes = steps * sizeof(uint2) + n * sizeof(ForestPin)
                           + (groups + 1) * sizeof(unsigned);
    auto status = workspace.reserve(&order, bytes);
    const auto stream = workspace.stream;
    if (status == cudaSuccess) {
        auto *pins = reinterpret_cast<ForestPin*>(order + steps);
        auto *offsets = reinterpret_cast<unsigned*>(pins + n);
        status = cudaMemcpyAsync(pins, host, n * sizeof(ForestPin), cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess && !single_tail)
            status = cudaMemcpyAsync(offsets, starts, (groups + 1) * sizeof(unsigned),
                                     cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess && seed) {
            // Single-pin destinations have implicit offsets. Reuse their
            // storage for source indices, in the same stream as the walk.
            const unsigned blocks = (groups - 1 + seed_warps - 1) / seed_warps;
            initial_sources<<<blocks, 32 * seed_warps, 0, stream>>>(pins, offsets, groups, n - groups);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess) {
            const auto launch = [&](auto kernel) {
                kernel<<<1, forest_threads, 0, stream>>>(pins, offsets, n, groups, steps, order);
                return cudaGetLastError();
            };
            const auto run = [&](auto candidate) {
                using C = decltype(candidate);
                if (count <= 1024) return single_tail ? launch(prim<1, true, C>) : launch(prim<1, false, C>);
                if (count <= 2048) return single_tail ? launch(prim<2, true, C>) : launch(prim<2, false, C>);
                if (count <= 3072) return single_tail ? launch(prim<3, true, C>) : launch(prim<3, false, C>);
                if (count <= 4096) return single_tail ? launch(prim<4, true, C>) : launch(prim<4, false, C>);
                if (count <= 6144) return single_tail ? launch(prim<6, true, C>) : launch(prim<6, false, C>);
                return single_tail ? launch(prim<8, true, C>) : launch(prim<8, false, C>);
            };
            status = steps >= 64 && fits_grid(host, n, starts[1]) ? run(GridChoice{}) : run(Choice{});
        }
        if (status == cudaSuccess)
            status = cudaMemcpyAsync(output, order, steps * sizeof(uint2), cudaMemcpyDeviceToHost, stream);
    }
    return workspace.finish(status);
}
