// Batched nearest external terminal for each source. All coordinates and
// costs are integer nanometres. Host sorting makes the low word of the key
// an exact lexicographic tie breaker, independent of warp scheduling.
#include <cuda_runtime.h>
#include <cstdint>

struct Terminal {
    int x, y;
    unsigned group, layer;
};
static_assert(sizeof(Terminal) == 16);

static __global__ void nearest(const Terminal *points, unsigned n, unsigned grid,
                               unsigned *indices) {
    const unsigned i = (blockIdx.x * blockDim.x + threadIdx.x) / 32;
    if (i >= n) return;
    const unsigned lane = threadIdx.x % 32;
    const Terminal p = points[i];
    unsigned long long best = ~0ull;
    for (unsigned j = lane; j < n; j += 32) {
        const Terminal q = points[j];
        if (q.group == p.group) continue;
        const unsigned dx = abs(p.x - q.x), dy = abs(p.y - q.y);
        const unsigned cost = max(dx, dy) + min(dx, dy) / 2 + (p.layer != q.layer ? grid : 0);
        const auto key = (static_cast<unsigned long long>(cost) << 32) | j;
        best = min(best, key);
    }
    for (int delta = 16; delta; delta >>= 1) {
        best = min(best, __shfl_down_sync(0xffffffffu, best, delta));
    }
    if (lane == 0) indices[i] = static_cast<unsigned>(best);
}

// The caller supplies checked, nonempty arrays. One bounded allocation and
// a private stream per invocation allow concurrent independent portfolio arms.
extern "C" int route_nearest(const Terminal *host, unsigned n, unsigned grid,
                              unsigned *output) {
    cudaStream_t stream;
    auto status = cudaStreamCreateWithFlags(&stream, cudaStreamNonBlocking);
    if (status != cudaSuccess) return status;
    Terminal *points = nullptr;
    status = cudaMalloc(&points, n * (sizeof(Terminal) + sizeof(unsigned)));
    if (status == cudaSuccess) {
        unsigned *indices = reinterpret_cast<unsigned *>(points + n);
        status = cudaMemcpyAsync(points, host, n * sizeof(Terminal), cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess) {
            nearest<<<(n + 7) / 8, 256, 0, stream>>>(points, n, grid, indices);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess)
            status = cudaMemcpyAsync(output, indices, n * sizeof(unsigned), cudaMemcpyDeviceToHost, stream);
        const auto sync = cudaStreamSynchronize(stream);
        if (status == cudaSuccess) status = sync;
        const auto released = cudaFree(points);
        if (status == cudaSuccess) status = released;
    }
    cudaStreamDestroy(stream);
    return status;
}

extern "C" int route_warm() {
    return cudaFree(nullptr);
}

// Each warp ranks up to 31 overlapping copper boxes for one query.
// Dense rows are marked for scalar processing. Ties stay in copper order.
static __global__ void contacts(const int4 *boxes, unsigned n, unsigned short *out) {
    const unsigned i = (blockIdx.x * blockDim.x + threadIdx.x) / 32;
    const unsigned lane = threadIdx.x % 32;
    if (i >= n) return;
    const int4 a = boxes[i];
    unsigned count = 0;
    for (unsigned start = 0; start < n; start += 32) {
        const unsigned j = start + lane;
        const int4 b = boxes[min(j, n - 1)];
        const bool hit = j < n && j != i && a.x <= b.z && b.x <= a.z && a.y <= b.w && b.y <= a.w;
        const unsigned word = __ballot_sync(0xffffffffu, hit);
        if (word) {
            const unsigned pos = count + __popc(word & ((1u << lane) - 1u));
            if (hit && pos < 31) out[i * 32 + 1 + pos] = j;
            count += __popc(word);
            if (count >= 32) break;
        }
    }
    if (lane == 0) out[i * 32] = count;
}

extern "C" int route_contacts(const int32_t *host, unsigned n, unsigned short *out) {
    if (!n || n > 65535) return cudaErrorInvalidValue;
    cudaStream_t stream;
    auto status = cudaStreamCreateWithFlags(&stream, cudaStreamNonBlocking);
    if (status != cudaSuccess) return status;
    const unsigned bytes = 32 * n * sizeof(unsigned short);
    int4 *boxes = nullptr;
    status = cudaMalloc(&boxes, n * sizeof(int4) + bytes);
    if (status == cudaSuccess) {
        auto *words = reinterpret_cast<unsigned short*>(boxes + n);
        status = cudaMemcpyAsync(boxes, host, n * sizeof(int4), cudaMemcpyHostToDevice, stream);
        if (status == cudaSuccess) {
            status = cudaMemsetAsync(words, 0, bytes, stream);
        }
        if (status == cudaSuccess) {
            contacts<<<(n + 7) / 8, 256, 0, stream>>>(boxes, n, words);
            status = cudaGetLastError();
        }
        if (status == cudaSuccess)
            status = cudaMemcpyAsync(out, words, bytes, cudaMemcpyDeviceToHost, stream);
        const auto sync = cudaStreamSynchronize(stream);
        const auto released = cudaFree(boxes);
        if (status == cudaSuccess) status = sync;
        if (status == cudaSuccess) status = released;
    }
    cudaStreamDestroy(stream);
    return status;
}
