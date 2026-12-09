# Windows server memory gate

Use an interactive Windows desktop, a release build of the current server and a
disposable staging directory. Build the test server with `LUEYING_NO_UIACCESS=1`
so it can run outside the signed install directory. Place `main.pyd4`,
`collocation.bin` and `lueying-ext-host.exe` beside it. Point the probe at a
directory with `rerank-unified.safetensors` and `rerank-head.safetensors`. Do not run the installed server binary
or run from a service desktop.

```powershell
cargo build --release -p lueying-win-e2e --example memory
$probe = ".\target\release\examples\memory.exe"
& $probe "$stage\lueying-server.exe" $models ceramic
if ($LASTEXITCODE) { throw "ceramic failed" }
& $probe "$stage\lueying-server.exe" $models glass
if ($LASTEXITCODE) { throw "glass failed" }
```

The probe creates a new profile and pipe per run, suppresses the global input
hook/TSF bridge, and sends fixed input through the real server protocol. It
checks the unified reranker ran, composition and commits worked, the toolbar and
candidate window were actually visible in **the child's PID**, and the candidate
window hid after use. The profile path printed at startup contains its log. It
does not register a DLL, inject global keystrokes, or write personal settings.

The two limits are on the server's **total physical working set**, not private
commit or GPU memory:

- Resident: `WorkingSetSize <= 130 MiB` after 24 commits and eight seconds idle,
  with the host still connected and the toolbar still running.
- Peak: `PeakWorkingSetSize <= 200 MiB` from process creation through startup,
  eight strip/grid/typing rounds and the first key after the idle period. This
  is the kernel high-water mark, not the maximum of periodically sampled values.

Private working set and private commit are separate diagnostic columns. A
Windows working-set ceiling can evict cold pages without freeing their virtual
allocations; do not report a working-set reduction as a reduction in commit.
Also compare key-reply percentiles and the first key after idle; these are IPC
timings, not physical-key-to-present latency. The probe checks native window
visibility, not the instant pixels reach the display.

Use `--measure-only` as the last argument when measuring a known over-budget
baseline; resource, input and window checks still apply. Alternate fresh
baseline and changed processes on the same machine, with identical assets, and
compare medians without discarding failed gates. `headless` is a useful control
for engine memory, **not** a substitute for either live-material run.

For a lifetime regression, append `--rounds 48`. Starting at 24 rounds the
probe also fails if the mean private commit of the last four rounds exceeds
that of rounds 5 through 8 by more than 64 MiB. This catches growth across
show/hide cycles that the physical working-set limit could otherwise conceal.
