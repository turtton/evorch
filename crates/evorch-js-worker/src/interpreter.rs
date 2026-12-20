//! The only Windows worker entry. The native process never links QuickJS.
//! A validated guest has only the three protocol streams, clocks and randomness.
use wasmi::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};
use wasmi_wasi::{WasiCtx, WasiCtxBuilder};

struct State {
    wasi: WasiCtx,
    limits: StoreLimits,
}

pub(super) fn run(bytes: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = Config::default();
    config
        .set_max_recursion_depth(4096)
        .set_max_stack_height(8 << 20);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, bytes)?;
    let mut linker = Linker::<State>::new(&engine);
    wasmi_wasi::add_to_linker(&mut linker, |state| &mut state.wasi)?;
    // No inherit_env, arguments, preopened directories, sockets or custom
    // host functions. QuickJS also enforces the per-request memory limit.
    let state = State {
        wasi: WasiCtxBuilder::new().inherit_stdio().build(),
        limits: StoreLimitsBuilder::new()
            .instances(1)
            .memories(1)
            .tables(1)
            .memory_size(512 << 20)
            .table_elements(65536)
            .build(),
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|state| &mut state.limits);
    let instance = linker.instantiate_and_start(&mut store, &module)?;
    let start = instance.get_typed_func::<(), ()>(&store, "_start")?;
    match start.call(&mut store, ()) {
        Ok(()) => Ok(()),
        Err(error) if error.i32_exit_status() == Some(0) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
