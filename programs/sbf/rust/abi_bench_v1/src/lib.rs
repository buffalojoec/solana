//! ABIv1 entrypoint of the ABI benchmark programs. Accounts are pinocchio
//! `AccountView`s built from the SIMD-0449 account pointers, so the program
//! pays nothing to find its accounts.

use {
    core::{mem::MaybeUninit, ptr::write_bytes, slice},
    pinocchio::{
        AccountView, Address, ProgramResult, SUCCESS,
        account::MAX_PERMITTED_DATA_INCREASE,
        address::MAX_SEEDS,
        cpi::{CpiAccount, Seed, Signer, invoke_signed_unchecked},
        error::ProgramError,
        instruction::{InstructionAccount, InstructionView},
    },
    solana_sbf_rust_abi_bench_dep::{AbiAccount, CpiAccountMeta, process_instruction},
};

pinocchio::no_allocator!();
pinocchio::default_panic_handler!();

#[repr(transparent)]
struct AbiV1Account(AccountView);

impl AbiAccount for AbiV1Account {
    #[inline(always)]
    fn address(&self) -> &Address {
        self.0.address()
    }

    #[inline(always)]
    fn owner(&self) -> &Address {
        self.0.owner()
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
        self.0.data_len()
    }

    #[inline(always)]
    unsafe fn data(&self) -> &[u8] {
        // Safety: the runtime places `data_len` bytes of account data right
        // after the account header; the caller upholds aliasing.
        unsafe { slice::from_raw_parts(self.0.data_ptr(), self.0.data_len()) }
    }

    #[inline(always)]
    unsafe fn data_mut(&self) -> &mut [u8] {
        // Safety: as above; the input buffer is writable and the caller
        // upholds aliasing.
        unsafe { slice::from_raw_parts_mut(self.0.data_ptr().cast_mut(), self.0.data_len()) }
    }

    #[inline(always)]
    fn is_same_account(&self, other: &Self) -> bool {
        // Duplicate accounts share the same serialized header.
        self.0 == other.0
    }

    #[inline(always)]
    fn resize(&self, new_len: usize) -> ProgramResult {
        // Mirrors pinocchio's checked `Resize`. Without its deserializer, the
        // original length is recorded in the header padding on the first
        // resize, plus one so that zero means unrecorded. Like pinocchio's, it
        // assumes no CPI callee resized the account first.
        let account = self.0.account_ptr().cast_mut();
        // Safety: the runtime serialized this account header, and no other
        // reference to it is alive.
        let padding = unsafe { &mut (*account).padding };
        let original_len = match u32::from_le_bytes(*padding).checked_sub(1) {
            Some(original_len) => original_len as usize,
            None => {
                let original_len = self.0.data_len();
                let recorded = u32::try_from(original_len)
                    .ok()
                    .and_then(|len| len.checked_add(1))
                    .ok_or(ProgramError::InvalidRealloc)?;
                *padding = recorded.to_le_bytes();
                original_len
            }
        };
        if new_len.saturating_sub(original_len) > MAX_PERMITTED_DATA_INCREASE {
            return Err(ProgramError::InvalidRealloc);
        }

        let old_len = self.0.data_len();
        if let Some(added) = new_len.checked_sub(old_len) {
            // Safety: the runtime reserves `MAX_PERMITTED_DATA_INCREASE` bytes
            // after the original data, and `AbiAccount::resize` callers hold
            // no reference to the account data.
            unsafe { write_bytes(self.0.data_ptr().cast_mut().add(old_len), 0, added) };
        }
        // Safety: as above.
        unsafe { (*account).data_len = new_len as u64 };
        Ok(())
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

        let instruction_accounts = accounts.each_ref().map(|meta| {
            InstructionAccount::new(meta.account.0.address(), meta.is_writable, meta.is_signer)
        });
        let cpi_accounts = accounts
            .each_ref()
            .map(|meta| CpiAccount::from(&meta.account.0));

        let mut seeds = [const { MaybeUninit::<Seed>::uninit() }; MAX_SEEDS];
        for (slot, seed) in seeds.iter_mut().zip(signer_seeds) {
            slot.write(Seed::from(*seed));
        }
        // Safety: the first `signer_seeds.len()` seeds were initialized above.
        let seeds =
            unsafe { slice::from_raw_parts(seeds.as_ptr().cast::<Seed>(), signer_seeds.len()) };
        let signer = Signer::from(seeds);
        let signers = if signer_seeds.is_empty() {
            &[][..]
        } else {
            slice::from_ref(&signer)
        };

        // Safety: `AbiAccount::invoke_signed` requires that no reference to
        // account data is alive across the call.
        unsafe {
            invoke_signed_unchecked(
                &InstructionView {
                    program_id: program.0.address(),
                    data,
                    accounts: &instruction_accounts,
                },
                &cpi_accounts,
                signers,
            );
        }
        Ok(())
    }
}

/// SIMD-0683 passes the instruction data address and length in `r2` and `r3`,
/// the SIMD-0449 account pointers in `r4` (duplicates point to the original),
/// and their count in `r5`. The program id follows the instruction data.
///
/// # Safety
///
/// Requires the `direct_account_pointers_in_program_input` (SIMD-0449) and
/// `pass_input_metadata_in_vm_r3_r5` (SIMD-0683) features. Without them, `r2`
/// to `r5` do not hold these inputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn entrypoint(
    _input: *mut u8,
    instruction_data: *const u8,
    instruction_data_len: u64,
    account_pointers: *const AccountView,
    accounts_len: u64,
) -> u64 {
    // Safety: the runtime passes valid addresses and lengths, places the
    // program id right after the instruction data, and `AbiV1Account` is a
    // transparent `AccountView`, which is a `repr(C)` header pointer.
    let (program_id, accounts, instruction_data) = unsafe {
        (
            &*instruction_data
                .add(instruction_data_len as usize)
                .cast::<Address>(),
            slice::from_raw_parts(
                account_pointers.cast::<AbiV1Account>(),
                accounts_len as usize,
            ),
            slice::from_raw_parts(instruction_data, instruction_data_len as usize),
        )
    };

    match process_instruction(program_id, accounts, instruction_data) {
        Ok(()) => SUCCESS,
        Err(error) => error.into(),
    }
}
