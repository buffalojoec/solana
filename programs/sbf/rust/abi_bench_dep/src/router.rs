//! A multi-hop router, modeled on mainnet aggregators.

use {
    crate::{AbiAccount, CpiAccountMeta, read_u64, swap, token},
    core::mem::size_of,
    solana_address::address_eq,
    solana_program_error::{ProgramError, ProgramResult},
};

pub const ROUTE_DISCRIMINATOR: u8 = 200;

const HOP_ACCOUNTS: usize = 10;

/// `swap_program` is not validated, unlike mainnet aggregators' allowlists.
/// The router signs for no PDA, so a callee only gets the privileges the
/// transaction already granted.
pub(crate) fn process_route<A: AbiAccount>(accounts: &[A], payload: &[u8]) -> ProgramResult {
    let amount_in = read_u64(payload, 0)?;
    let minimum_amount_out = read_u64(payload, size_of::<u64>())?;

    let [
        swap_program,
        user_transfer_authority,
        token_program,
        hop_accounts @ ..,
    ] = accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let (hops, remainder) = hop_accounts.as_chunks::<HOP_ACCOUNTS>();
    if hops.is_empty() || !remainder.is_empty() {
        return Err(ProgramError::NotEnoughAccountKeys);
    }

    let mut amount = amount_in;
    for hop in hops {
        let [
            swap,
            pool_authority,
            user_source,
            pool_source,
            pool_destination,
            user_destination,
            pool_mint,
            pool_fee_account,
            source_mint,
            destination_mint,
        ] = hop;

        let balance_before = token_balance(user_destination, token_program)?;

        // Slippage is checked once, on the final amount.
        let data = swap::swap_data(amount, 0);
        A::invoke_signed(
            swap_program,
            &[
                CpiAccountMeta::readonly(swap),
                CpiAccountMeta::readonly(pool_authority),
                CpiAccountMeta::readonly_signer(user_transfer_authority),
                CpiAccountMeta::writable(user_source),
                CpiAccountMeta::writable(pool_source),
                CpiAccountMeta::writable(pool_destination),
                CpiAccountMeta::writable(user_destination),
                CpiAccountMeta::writable(pool_mint),
                CpiAccountMeta::writable(pool_fee_account),
                CpiAccountMeta::readonly(source_mint),
                CpiAccountMeta::readonly(destination_mint),
                CpiAccountMeta::readonly(token_program),
                CpiAccountMeta::readonly(token_program),
                CpiAccountMeta::readonly(token_program),
            ],
            &data,
            &[],
        )?;

        amount = token_balance(user_destination, token_program)?
            .checked_sub(balance_before)
            .ok_or(ProgramError::ArithmeticOverflow)?;
    }

    if amount < minimum_amount_out {
        return Err(ProgramError::InvalidArgument);
    }
    Ok(())
}

fn token_balance<A: AbiAccount>(account: &A, token_program: &A) -> Result<u64, ProgramError> {
    if !address_eq(account.owner(), token_program.address()) {
        return Err(ProgramError::IncorrectProgramId);
    }
    // Safety: the router never borrows account data mutably, and the borrow
    // ends before the next CPI.
    token::unpack_amount(unsafe { account.data() })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use {
        super::*,
        crate::{
            test_utils::{TestAccount, take_recorded_cpis},
            token::tests::{DECIMALS, mint_data, token_account_data},
        },
        solana_address::Address,
        std::{vec, vec::Vec},
    };

    const ROUTE_HEADER_ACCOUNTS: usize = 3;
    const HOP_USER_DESTINATION: usize = 5;
    const SWAP_ACCOUNTS: usize = 14;

    fn route_accounts(hops: usize) -> Vec<TestAccount> {
        let token_program = TestAccount::new(Address::default(), vec![]).readonly();
        let token_program_id = *token_program.address();
        let user = TestAccount::new(Address::default(), vec![])
            .signer()
            .readonly();
        let mut accounts = vec![
            TestAccount::new(Address::default(), vec![]).readonly(),
            user.clone(),
            token_program,
        ];
        for _ in 0..hops {
            let mint = TestAccount::new(token_program_id, mint_data(DECIMALS)).readonly();
            let user_destination = TestAccount::new(
                token_program_id,
                token_account_data(mint.address(), user.address(), 0),
            );
            accounts.extend((0..HOP_ACCOUNTS).map(|position| {
                if position == HOP_USER_DESTINATION {
                    user_destination.clone()
                } else {
                    TestAccount::new(Address::default(), vec![])
                }
            }));
        }
        accounts
    }

    fn route_payload(amount_in: u64, minimum_amount_out: u64) -> Vec<u8> {
        let mut payload = amount_in.to_le_bytes().to_vec();
        payload.extend_from_slice(&minimum_amount_out.to_le_bytes());
        payload
    }

    fn swap_amount_in(data: &[u8]) -> u64 {
        let [swap::SWAP_DISCRIMINATOR, payload @ ..] = data else {
            panic!("not a swap: {data:?}");
        };
        read_u64(payload, 0).unwrap()
    }

    #[test]
    fn test_process_route() {
        // Fail - no hops.
        assert_eq!(
            process_route(&route_accounts(0), &route_payload(10, 0)),
            Err(ProgramError::NotEnoughAccountKeys)
        );

        // Fail - incomplete hop.
        {
            let mut accounts = route_accounts(1);
            accounts.pop();
            assert_eq!(
                process_route(&accounts, &route_payload(10, 0)),
                Err(ProgramError::NotEnoughAccountKeys)
            );
        }

        // Fail - the received amount is read from an account the token
        // program does not own.
        {
            let mut accounts = route_accounts(1);
            accounts[ROUTE_HEADER_ACCOUNTS + HOP_USER_DESTINATION] =
                TestAccount::new(Address::default(), vec![0; token::ACCOUNT_LEN]);
            assert_eq!(
                process_route(&accounts, &route_payload(10, 0)),
                Err(ProgramError::IncorrectProgramId)
            );
        }

        // Fail - nothing received.
        take_recorded_cpis();
        assert_eq!(
            process_route(&route_accounts(2), &route_payload(10, 1)),
            Err(ProgramError::InvalidArgument)
        );

        // Success - one swap per hop, each spending what the previous hop
        // received; recorded CPIs move no tokens, so later hops get zero.
        take_recorded_cpis();
        let accounts = route_accounts(2);
        assert_eq!(process_route(&accounts, &route_payload(10, 0)), Ok(()));
        let cpis = take_recorded_cpis();
        assert_eq!(cpis.len(), 2);
        for (cpi, expected_amount_in) in cpis.iter().zip([10, 0]) {
            assert_eq!(cpi.program, *accounts[0].address());
            assert_eq!(cpi.accounts.len(), SWAP_ACCOUNTS);
            assert_eq!(swap_amount_in(&cpi.data), expected_amount_in);
            assert!(cpi.signer_seeds.is_empty());
        }
    }
}
