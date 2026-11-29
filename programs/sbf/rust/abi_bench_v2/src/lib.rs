//! ABIv2 entrypoint of the ABI benchmark programs. Built with
//! `cargo build-sbf --arch v3 --abi-v2`; it compiles for every target only so
//! the workspace builds.

use {
    core::{mem::MaybeUninit, slice},
    solana_address::{Address, MAX_SEEDS},
    solana_program_error::{ProgramError, ProgramResult},
    solana_sbf_rust_abi_bench_dep::{AbiAccount, CpiAccountMeta, process_instruction},
    solana_transaction_context::{
        instruction::InstructionFrame,
        instruction_accounts::InstructionAccount,
        transaction::TransactionFrame,
        transaction_accounts::AccountSharedFields,
        vm_addresses::{ACCOUNT_METADATA_AREA, TRANSACTION_FRAME_ADDRESS},
        vm_slice::VmSlice,
    },
};

/// Murmur3 hash of `sol_log_`.
#[cfg(target_os = "solana")]
const SOL_LOG: u64 = 0x207559bd;

// Murmur3 hashes of the ABIv2 syscall names, which SBPF v3 calls by hash.
const SOL_SET_BUFFER_LENGTH: u64 = 0x713026f5;
const SOL_INVOKE_SIGNED_ABI_V2: u64 = 0x66a6c32c;

const SUCCESS: u64 = 0;

#[cfg(target_os = "solana")]
#[global_allocator]
static ALLOCATOR: NoAllocator = NoAllocator;

#[cfg(target_os = "solana")]
struct NoAllocator;

// Safety: `alloc` always fails by returning null, which `GlobalAlloc` allows,
// so no memory is ever handed out or freed.
#[cfg(target_os = "solana")]
unsafe impl core::alloc::GlobalAlloc for NoAllocator {
    unsafe fn alloc(&self, _layout: core::alloc::Layout) -> *mut u8 {
        core::ptr::null_mut()
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: core::alloc::Layout) {}
}

#[cfg(target_os = "solana")]
#[unsafe(no_mangle)]
extern "C" fn custom_panic(_info: &core::panic::PanicInfo<'_>) {
    let message = b"** PANICKED **";
    // Safety: `sol_log_` reads `len` bytes at `message`.
    unsafe { syscall2(SOL_LOG, message.as_ptr() as u64, message.len() as u64) };
}

#[repr(transparent)]
struct AbiV2Account(InstructionAccount);

impl AbiV2Account {
    #[inline(always)]
    fn shared_fields(&self) -> &AccountSharedFields {
        // Safety: instruction accounts only reference transaction accounts.
        unsafe { shared_fields(self.0.index_in_transaction) }
    }

    #[inline(always)]
    fn index_in_transaction(&self) -> u64 {
        u64::from(self.0.index_in_transaction)
    }
}

impl AbiAccount for AbiV2Account {
    #[inline(always)]
    fn address(&self) -> &Address {
        &self.shared_fields().key
    }

    #[inline(always)]
    fn owner(&self) -> &Address {
        &self.shared_fields().owner
    }

    #[inline(always)]
    fn is_signer(&self) -> bool {
        self.0.is_signer()
    }

    #[inline(always)]
    fn is_writable(&self) -> bool {
        self.0.is_writable()
    }

    #[inline(always)]
    fn data_len(&self) -> usize {
        self.shared_fields().payload.len() as usize
    }

    #[inline(always)]
    unsafe fn data(&self) -> &[u8] {
        let payload = &self.shared_fields().payload;
        // Safety: the runtime maps the account payload at `payload`; the
        // caller upholds aliasing.
        unsafe { slice::from_raw_parts(payload.ptr() as *const u8, payload.len() as usize) }
    }

    #[inline(always)]
    unsafe fn data_mut(&self) -> &mut [u8] {
        let payload = &self.shared_fields().payload;
        // Safety: as above. The runtime rejects writes to payloads the
        // instruction may not modify.
        unsafe { slice::from_raw_parts_mut(payload.ptr() as *mut u8, payload.len() as usize) }
    }

    #[inline(always)]
    fn is_same_account(&self, other: &Self) -> bool {
        self.0.index_in_transaction == other.0.index_in_transaction
    }

    #[inline(always)]
    fn resize(&self, new_len: usize) -> ProgramResult {
        set_buffer_length(self.shared_fields().payload.ptr(), new_len)
    }

    #[inline(always)]
    fn invoke_signed<const ACCOUNTS: usize>(
        program: &Self,
        accounts: &[CpiAccountMeta<'_, Self>; ACCOUNTS],
        data: &[u8],
        signer_seeds: &[&[u8]],
    ) -> ProgramResult {
        if signer_seeds.len() > MAX_SEEDS {
            return Err(ProgramError::MaxSeedLengthExceeded);
        }

        // Safety: the runtime maps the transaction frame at
        // `TRANSACTION_FRAME_ADDRESS` for the whole execution.
        let transaction_frame = unsafe { &*(TRANSACTION_FRAME_ADDRESS as *const TransactionFrame) };

        let data_scratchpad = transaction_frame.cpi_data_scratchpad.ptr();
        set_buffer_length(data_scratchpad, data.len())?;
        // Safety: the scratchpad was just sized to `data.len()` bytes.
        unsafe { slice::from_raw_parts_mut(data_scratchpad as *mut u8, data.len()) }
            .copy_from_slice(data);

        let accounts_scratchpad = transaction_frame.cpi_accounts_scratchpad.ptr();
        set_buffer_length(
            accounts_scratchpad,
            ACCOUNTS.saturating_mul(size_of::<InstructionAccount>()),
        )?;
        // Safety: the scratchpad was just sized to `ACCOUNTS` entries.
        let cpi_accounts = unsafe {
            slice::from_raw_parts_mut(accounts_scratchpad as *mut InstructionAccount, ACCOUNTS)
        };
        for (cpi_account, meta) in cpi_accounts.iter_mut().zip(accounts) {
            *cpi_account = InstructionAccount::new(
                meta.account.0.index_in_transaction,
                meta.is_signer,
                meta.is_writable,
            );
        }

        let mut seeds = [const { MaybeUninit::<VmSlice<u8>>::uninit() }; MAX_SEEDS];
        for (slot, seed) in seeds.iter_mut().zip(signer_seeds) {
            slot.write(VmSlice::new(seed.as_ptr() as u64, seed.len() as u64));
        }
        let signer = VmSlice::<VmSlice<u8>>::new(seeds.as_ptr() as u64, signer_seeds.len() as u64);
        let signers_len = u64::from(!signer_seeds.is_empty());

        // Safety: the scratchpads hold the instruction, and `signer` points to
        // `signer_seeds.len()` initialized seeds that outlive the call.
        check_syscall(unsafe {
            syscall3(
                SOL_INVOKE_SIGNED_ABI_V2,
                program.index_in_transaction(),
                &signer as *const VmSlice<VmSlice<u8>> as u64,
                signers_len,
            )
        })
    }
}

/// # Safety
///
/// Must be called by the runtime as an ABIv2 program, which passes the
/// current instruction frame, its accounts, and its data in `r1` to `r5`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn entrypoint(
    instruction_frame: u64,
    instruction_accounts: u64,
    instruction_accounts_len: u64,
    instruction_data: u64,
    instruction_data_len: u64,
) -> u64 {
    // Safety: the runtime passes valid pointers and lengths for the current
    // instruction, and `AbiV2Account` is a transparent `InstructionAccount`.
    let (program_id, accounts, instruction_data) = unsafe {
        let instruction_frame = &*(instruction_frame as *const InstructionFrame);
        let program_id = &shared_fields(instruction_frame.program_account_index_in_tx).key;
        (
            program_id,
            slice::from_raw_parts(
                instruction_accounts as *const AbiV2Account,
                instruction_accounts_len as usize,
            ),
            slice::from_raw_parts(instruction_data as *const u8, instruction_data_len as usize),
        )
    };

    match process_instruction(program_id, accounts, instruction_data) {
        Ok(()) => SUCCESS,
        Err(error) => error.into(),
    }
}

/// # Safety
///
/// `index` must be less than the number of transaction accounts.
#[inline(always)]
unsafe fn shared_fields(index: u16) -> &'static AccountSharedFields {
    // Safety: the runtime maps one `AccountSharedFields` per transaction
    // account at `ACCOUNT_METADATA_AREA` for the whole execution.
    unsafe { &*(ACCOUNT_METADATA_AREA as *const AccountSharedFields).add(usize::from(index)) }
}

#[inline(always)]
fn set_buffer_length(base_address: u64, new_len: usize) -> ProgramResult {
    // Safety: `sol_set_buffer_length` validates that `base_address` starts a
    // resizable region.
    check_syscall(unsafe { syscall2(SOL_SET_BUFFER_LENGTH, base_address, new_len as u64) })
}

#[inline(always)]
fn check_syscall(result: u64) -> ProgramResult {
    if result == SUCCESS {
        Ok(())
    } else {
        Err(ProgramError::from(result))
    }
}

/// # Safety
///
/// The arguments must satisfy the syscall's contract.
#[inline(always)]
unsafe fn syscall2(hash: u64, arg1: u64, arg2: u64) -> u64 {
    // Safety: SBPF v3 dispatches calls to a syscall's hash to the syscall.
    let syscall: extern "C" fn(u64, u64) -> u64 = unsafe { core::mem::transmute(hash) };
    syscall(arg1, arg2)
}

/// # Safety
///
/// The arguments must satisfy the syscall's contract.
#[inline(always)]
unsafe fn syscall3(hash: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    // Safety: SBPF v3 dispatches calls to a syscall's hash to the syscall.
    let syscall: extern "C" fn(u64, u64, u64) -> u64 = unsafe { core::mem::transmute(hash) };
    syscall(arg1, arg2, arg3)
}
