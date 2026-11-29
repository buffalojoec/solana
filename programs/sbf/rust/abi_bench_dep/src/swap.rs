//! A constant product `Swap` that does about the work of SPL Token Swap's: it
//! validates the pool state, its PDA, vaults, mints, and token program, prices
//! the trade with a trade fee, then moves the tokens with two `TransferChecked`
//! CPIs, the second signed by the pool's PDA. Accounts, instruction data, and
//! the pool state size match SPL Token Swap.

use {
    crate::{AbiAccount, CpiAccountMeta, read_u64, token},
    core::mem::{align_of, size_of, transmute},
    solana_address::{Address, address_eq},
    solana_program_error::{ProgramError, ProgramResult},
};

pub const SWAP_DISCRIMINATOR: u8 = 1;

pub const SWAP_STATE_LEN: usize = 324;

/// 0.25%, a common mainnet trade fee.
pub const TRADE_FEE_NUMERATOR: u64 = 25;
pub const TRADE_FEE_DENOMINATOR: u64 = 10_000;

#[repr(C)]
struct SwapState {
    version: u8,
    is_initialized: u8,
    bump_seed: u8,
    token_program_id: Address,
    token_a: Address,
    token_b: Address,
    pool_mint: Address,
    token_mints: [u8; 64],
    pool_fee_account: Address,
    fees_and_curve: [u8; 97],
}

const _: () = assert!(size_of::<SwapState>() == SWAP_STATE_LEN);
const _: () = assert!(align_of::<SwapState>() == 1);

impl SwapState {
    fn load(bytes: &[u8]) -> Result<&Self, ProgramError> {
        if bytes.len() != SWAP_STATE_LEN {
            return Err(ProgramError::InvalidAccountData);
        }
        // Safety: the length matches, `SwapState` has alignment 1, and it is
        // valid for any bit pattern.
        let swap = unsafe { &*bytes.as_ptr().cast::<Self>() };
        if swap.is_initialized != 1 {
            return Err(ProgramError::UninitializedAccount);
        }
        Ok(swap)
    }
}

/// The amount out of a constant product swap of `amount_in`, after the trade
/// fee, rounded down.
fn swap_amount_out(amount_in: u64, reserve_in: u64, reserve_out: u64) -> Option<u64> {
    let (amount_in, reserve_in, reserve_out) = (
        u128::from(amount_in),
        u128::from(reserve_in),
        u128::from(reserve_out),
    );
    let trade_fee = amount_in
        .checked_mul(u128::from(TRADE_FEE_NUMERATOR))?
        .checked_div(u128::from(TRADE_FEE_DENOMINATOR))?
        .max(1);
    let invariant = reserve_in.checked_mul(reserve_out)?;
    let new_reserve_in = reserve_in.checked_add(amount_in.checked_sub(trade_fee)?)?;
    let quotient = invariant.checked_div(new_reserve_in)?;
    let new_reserve_out = if invariant.checked_rem(new_reserve_in)? == 0 {
        quotient
    } else {
        quotient.checked_add(1)?
    };
    let amount_out = u64::try_from(reserve_out.checked_sub(new_reserve_out)?).ok()?;
    (amount_out > 0).then_some(amount_out)
}

fn token_amount<A: AbiAccount>(
    account_info: &A,
    token_program_id: &Address,
) -> Result<u64, ProgramError> {
    if !address_eq(account_info.owner(), token_program_id) {
        return Err(ProgramError::IncorrectProgramId);
    }
    // Safety: the swap program never borrows account data mutably.
    token::unpack_amount(unsafe { account_info.data() })
}

fn mint_decimals<A: AbiAccount>(
    account_info: &A,
    token_program_id: &Address,
) -> Result<u8, ProgramError> {
    if !address_eq(account_info.owner(), token_program_id) {
        return Err(ProgramError::IncorrectProgramId);
    }
    // Safety: the swap program never borrows account data mutably.
    token::unpack_decimals(unsafe { account_info.data() })
}

pub(crate) fn process_swap<A: AbiAccount>(
    program_id: &Address,
    accounts: &[A],
    payload: &[u8],
) -> ProgramResult {
    let amount_in = read_u64(payload, 0)?;
    let minimum_amount_out = read_u64(payload, size_of::<u64>())?;

    let [
        swap_info,
        authority_info,
        user_transfer_authority_info,
        source_info,
        swap_source_info,
        swap_destination_info,
        destination_info,
        pool_mint_info,
        pool_fee_account_info,
        source_token_mint_info,
        destination_token_mint_info,
        source_token_program_info,
        destination_token_program_info,
        pool_token_program_info,
        ..,
    ] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };

    if !address_eq(swap_info.owner(), program_id) {
        return Err(ProgramError::IncorrectProgramId);
    }
    // Safety: the swap program never borrows account data mutably.
    let state = SwapState::load(unsafe { swap_info.data() })?;

    let bump_seed = [state.bump_seed];
    let signer_seeds: [&[u8]; 2] = [swap_info.address().as_ref(), &bump_seed];
    let authority = Address::create_program_address(&signer_seeds, program_id)
        .map_err(|_| ProgramError::InvalidSeeds)?;
    if !address_eq(authority_info.address(), &authority) {
        return Err(ProgramError::InvalidSeeds);
    }

    let is_vault = |info: &A| {
        address_eq(info.address(), &state.token_a) || address_eq(info.address(), &state.token_b)
    };
    if !is_vault(swap_source_info)
        || !is_vault(swap_destination_info)
        || address_eq(swap_source_info.address(), swap_destination_info.address())
        || address_eq(swap_source_info.address(), source_info.address())
        || address_eq(swap_destination_info.address(), destination_info.address())
        || !address_eq(pool_mint_info.address(), &state.pool_mint)
        || !address_eq(pool_fee_account_info.address(), &state.pool_fee_account)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    let token_program_id = &state.token_program_id;
    if !address_eq(pool_token_program_info.address(), token_program_id)
        || !address_eq(source_token_program_info.address(), token_program_id)
        || !address_eq(destination_token_program_info.address(), token_program_id)
    {
        return Err(ProgramError::IncorrectProgramId);
    }

    let reserve_in = token_amount(swap_source_info, token_program_id)?;
    let reserve_out = token_amount(swap_destination_info, token_program_id)?;
    mint_decimals(pool_mint_info, token_program_id)?;
    let source_decimals = mint_decimals(source_token_mint_info, token_program_id)?;
    let destination_decimals = mint_decimals(destination_token_mint_info, token_program_id)?;

    let amount_out = swap_amount_out(amount_in, reserve_in, reserve_out)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    if amount_out < minimum_amount_out {
        return Err(ProgramError::InvalidArgument);
    }

    TransferChecked {
        token_program: source_token_program_info,
        source: source_info,
        mint: source_token_mint_info,
        destination: swap_source_info,
        authority: user_transfer_authority_info,
    }
    .invoke(amount_in, source_decimals, &signer_seeds)?;
    TransferChecked {
        token_program: destination_token_program_info,
        source: swap_destination_info,
        mint: destination_token_mint_info,
        destination: destination_info,
        authority: authority_info,
    }
    .invoke(amount_out, destination_decimals, &signer_seeds)
}

struct TransferChecked<'a, A> {
    token_program: &'a A,
    source: &'a A,
    mint: &'a A,
    destination: &'a A,
    authority: &'a A,
}

impl<A: AbiAccount> TransferChecked<'_, A> {
    fn invoke(&self, amount: u64, decimals: u8, signer_seeds: &[&[u8]]) -> ProgramResult {
        let data = token::transfer_checked_data(amount, decimals);
        A::invoke_signed(
            self.token_program,
            &[
                CpiAccountMeta::writable(self.source),
                CpiAccountMeta::readonly(self.mint),
                CpiAccountMeta::writable(self.destination),
                CpiAccountMeta::readonly_signer(self.authority),
            ],
            &data,
            signer_seeds,
        )
    }
}

#[inline(always)]
pub(crate) fn swap_data(amount_in: u64, minimum_amount_out: u64) -> [u8; 17] {
    let mut data = [0; 17];
    let [discriminator, amounts @ ..] = &mut data;
    *discriminator = SWAP_DISCRIMINATOR;
    let (amount_in_bytes, minimum_amount_out_bytes) = amounts.split_at_mut(size_of::<u64>());
    amount_in_bytes.copy_from_slice(&amount_in.to_le_bytes());
    minimum_amount_out_bytes.copy_from_slice(&minimum_amount_out.to_le_bytes());
    data
}

#[derive(Clone, Debug, Default)]
pub struct SwapStateFields {
    pub bump_seed: u8,
    pub token_program_id: Address,
    pub token_a: Address,
    pub token_b: Address,
    pub pool_mint: Address,
    pub pool_fee_account: Address,
}

impl SwapStateFields {
    pub fn pack(&self) -> [u8; SWAP_STATE_LEN] {
        let swap = SwapState {
            version: 1,
            is_initialized: 1,
            bump_seed: self.bump_seed,
            token_program_id: self.token_program_id,
            token_a: self.token_a,
            token_b: self.token_b,
            pool_mint: self.pool_mint,
            token_mints: [0; 64],
            pool_fee_account: self.pool_fee_account,
            fees_and_curve: [0; 97],
        };
        // Safety: `SwapState` is `SWAP_STATE_LEN` bytes of byte arrays
        // (asserted above), so it has no padding.
        unsafe { transmute::<SwapState, [u8; SWAP_STATE_LEN]>(swap) }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use {
        super::*,
        crate::{
            test_utils::{RecordedCpi, TestAccount, take_recorded_cpis, unique_address},
            token::tests::{DECIMALS, mint_data, token_account_data},
        },
        std::{vec, vec::Vec},
    };

    const RESERVE: u64 = 1_000_000_000;
    const AMOUNT_IN: u64 = 1_000_000;
    /// `AMOUNT_IN` swapped with the trade fee against `RESERVE` of each token.
    const AMOUNT_OUT: u64 = 996_505;

    const SWAP: usize = 0;
    const AUTHORITY: usize = 1;
    const USER_TRANSFER_AUTHORITY: usize = 2;
    const SOURCE: usize = 3;
    const SWAP_SOURCE: usize = 4;
    const SWAP_DESTINATION: usize = 5;
    const DESTINATION: usize = 6;
    const SOURCE_MINT: usize = 9;
    const DESTINATION_MINT: usize = 10;
    const SOURCE_TOKEN_PROGRAM: usize = 11;
    const DESTINATION_TOKEN_PROGRAM: usize = 12;

    struct SwapFixture {
        program_id: Address,
        bump_seed: u8,
        accounts: Vec<TestAccount>,
    }

    impl SwapFixture {
        fn new() -> Self {
            let program_id = unique_address();
            let token_program = TestAccount::new(Address::default(), vec![]).readonly();
            let token_program_id = *token_program.address();
            let token_account = |mint: &TestAccount, owner: &Address, amount: u64| {
                TestAccount::new(
                    token_program_id,
                    token_account_data(mint.address(), owner, amount),
                )
            };

            let swap = TestAccount::new(program_id, vec![]).readonly();
            let (authority_address, bump_seed) =
                Address::find_program_address(&[swap.address().as_ref()], &program_id);
            let authority =
                TestAccount::with_address(authority_address, Address::default(), vec![]).readonly();
            let user = TestAccount::new(Address::default(), vec![])
                .signer()
                .readonly();
            let mint_a = TestAccount::new(token_program_id, mint_data(DECIMALS)).readonly();
            let mint_b = TestAccount::new(token_program_id, mint_data(DECIMALS)).readonly();
            let pool_mint = TestAccount::new(token_program_id, mint_data(DECIMALS));
            let vault_a = token_account(&mint_a, &authority_address, RESERVE);
            let vault_b = token_account(&mint_b, &authority_address, RESERVE);
            let pool_fee_account = token_account(&pool_mint, &unique_address(), 0);
            let user_a = token_account(&mint_a, user.address(), RESERVE);
            let user_b = token_account(&mint_b, user.address(), 0);

            let data = SwapStateFields {
                bump_seed,
                token_program_id,
                token_a: *vault_a.address(),
                token_b: *vault_b.address(),
                pool_mint: *pool_mint.address(),
                pool_fee_account: *pool_fee_account.address(),
            }
            .pack();
            swap.resize(SWAP_STATE_LEN).unwrap();
            // Safety: no other reference to the swap data is alive.
            unsafe { swap.data_mut().copy_from_slice(&data) };

            Self {
                program_id,
                bump_seed,
                accounts: vec![
                    swap,
                    authority,
                    user,
                    user_a,
                    vault_a,
                    vault_b,
                    user_b,
                    pool_mint,
                    pool_fee_account,
                    mint_a,
                    mint_b,
                    token_program.clone(),
                    token_program.clone(),
                    token_program,
                ],
            }
        }

        fn address(&self, position: usize) -> Address {
            *self.accounts[position].address()
        }

        fn swap(&self, minimum_amount_out: u64) -> ProgramResult {
            take_recorded_cpis();
            process_swap(
                &self.program_id,
                &self.accounts,
                &swap_data(AMOUNT_IN, minimum_amount_out)[1..],
            )
        }
    }

    #[test]
    fn test_process_swap() {
        // Fail - swap account owned by another program.
        {
            let mut fixture = SwapFixture::new();
            fixture.program_id = unique_address();
            assert_eq!(fixture.swap(0), Err(ProgramError::IncorrectProgramId));
        }

        // Fail - wrong pool authority.
        {
            let mut fixture = SwapFixture::new();
            fixture.accounts[AUTHORITY] = TestAccount::new(Address::default(), vec![]);
            assert_eq!(fixture.swap(0), Err(ProgramError::InvalidSeeds));
        }

        // Fail - swapping a vault for itself.
        {
            let mut fixture = SwapFixture::new();
            fixture.accounts[SWAP_DESTINATION] = fixture.accounts[SWAP_SOURCE].clone();
            assert_eq!(fixture.swap(0), Err(ProgramError::InvalidAccountData));
        }

        // Fail - the payout would go through an unknown program.
        {
            let mut fixture = SwapFixture::new();
            fixture.accounts[DESTINATION_TOKEN_PROGRAM] =
                TestAccount::new(Address::default(), vec![]);
            assert_eq!(fixture.swap(0), Err(ProgramError::IncorrectProgramId));
        }

        // Fail - output below the minimum.
        {
            let fixture = SwapFixture::new();
            assert_eq!(
                fixture.swap(AMOUNT_OUT + 1),
                Err(ProgramError::InvalidArgument)
            );
        }
        assert_eq!(take_recorded_cpis(), vec![]);

        // Success
        let fixture = SwapFixture::new();
        assert_eq!(fixture.swap(AMOUNT_OUT), Ok(()));
        let signer_seeds = vec![
            fixture.address(SWAP).as_ref().to_vec(),
            vec![fixture.bump_seed],
        ];
        assert_eq!(
            take_recorded_cpis(),
            vec![
                RecordedCpi {
                    program: fixture.address(SOURCE_TOKEN_PROGRAM),
                    accounts: vec![
                        (fixture.address(SOURCE), true, false),
                        (fixture.address(SOURCE_MINT), false, false),
                        (fixture.address(SWAP_SOURCE), true, false),
                        (fixture.address(USER_TRANSFER_AUTHORITY), false, true),
                    ],
                    data: token::transfer_checked_data(AMOUNT_IN, DECIMALS).to_vec(),
                    signer_seeds: signer_seeds.clone(),
                },
                RecordedCpi {
                    program: fixture.address(DESTINATION_TOKEN_PROGRAM),
                    accounts: vec![
                        (fixture.address(SWAP_DESTINATION), true, false),
                        (fixture.address(DESTINATION_MINT), false, false),
                        (fixture.address(DESTINATION), true, false),
                        (fixture.address(AUTHORITY), false, true),
                    ],
                    data: token::transfer_checked_data(AMOUNT_OUT, DECIMALS).to_vec(),
                    signer_seeds,
                },
            ]
        );
    }

    #[test]
    fn test_swap_amount_out() {
        // Fail - output rounds to zero.
        assert_eq!(swap_amount_out(1, RESERVE, 1), None);

        // Success
        assert_eq!(
            swap_amount_out(AMOUNT_IN, RESERVE, RESERVE),
            Some(AMOUNT_OUT)
        );
    }
}
