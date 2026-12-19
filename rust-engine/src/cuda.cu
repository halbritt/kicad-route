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
        cudaFree(points);
    }
    cudaStreamDestroy(stream);
    return status;
}
