"""Balancer V2 WeightedMath invariant and swap calculations."""

from balancer_fixed_point_reference import (
    complement,
    div_down,
    div_up,
    mul_down,
    mul_up,
    pow_down,
    pow_up,
)
from evm_shim import ONE, EVMRevertError, PowVersion

_MIN_WEIGHT = int(0.01 * 10**18)
# Having a minimum normalized weight imposes a limit on the maximum number of tokens;
# i.e., the largest possible pool is one where all tokens have exactly the minimum weight.
_MAX_WEIGHTED_TOKENS = 100

# Pool limits that arise from limitations in the fixed point power function (and the imposed 1:100
# maximum weight ratio).

# Swap limits: amounts swapped may not be larger than this percentage of total balance.
_MAX_IN_RATIO = int(0.3 * 10**18)
_MAX_OUT_RATIO = int(0.3 * 10**18)


# Invariant growth limit: non-proportional joins cannot cause the invariant to increase by more than
# this ratio.
_MAX_INVARIANT_RATIO = 3 * 10**18
# Invariant shrink limit: non-proportional exits cannot cause the invariant to decrease by less than
# this ratio.
_MIN_INVARIANT_RATIO = int(0.7 * 10**18)


def calculate_invariant(
    normalized_weights: list[int],
    balances: list[int],
    *,
    version: PowVersion = PowVersion.V1,
) -> int:
    """Calculate invariant.

    Returns:
        The computed integer value.

    Raises:
        EVMRevertError: See function documentation.

    """
    invariant = ONE

    for i in range(len(normalized_weights)):
        invariant = mul_down(
            invariant,
            pow_down(balances[i], normalized_weights[i], version=version),
        )

    if invariant <= 0:
        raise EVMRevertError(error="ZERO_INVARIANT")

    return invariant


def _calc_out_given_in(
    balance_in: int,
    weight_in: int,
    balance_out: int,
    weight_out: int,
    amount_in: int,
    *,
    version: PowVersion = PowVersion.V1,
) -> int:
    """Compute how many tokens can be taken out of a pool if `amountIn` are sent, given the.

    current balances and weights.

    Returns:
        The computed integer value.

    Raises:
        EVMRevertError: See function documentation.

    """
    # ********************************************************************************************
    # outGivenIn                                                                                //
    # aO = amountOut                                                                            //
    # bO = balanceOut                                                                           //
    # bI = balanceIn              /      /            bI             \    (wI / wO) \           //
    # aI = amountIn    aO = bO * |  1 - | --------------------------  | ^            |          //
    # wI = weightIn               \      \       ( bI + aI )         /              /           //
    # wO = weightOut                                                                            //
    # *******************************************************************************************/

    # Amount out, so we round down overall.

    # The multiplication rounds down, and the subtrahend (power) rounds up (so the base rounds up
    # too). Because bI / (bI + aI) <= 1, the exponent rounds down.

    # // Cannot exceed maximum in ratio
    if amount_in > mul_down(
        balance_in,
        _MAX_IN_RATIO,
    ):
        raise EVMRevertError(error="MAX_IN_RATIO")

    denominator = balance_in + amount_in
    base = div_up(balance_in, denominator)
    exponent = div_down(weight_in, weight_out)
    power = pow_up(base, exponent, version=version)
    return int(mul_down(balance_out, complement(power)))


def _calc_in_given_out(
    balance_in: int,
    weight_in: int,
    balance_out: int,
    weight_out: int,
    amount_out: int,
    *,
    version: PowVersion = PowVersion.V1,
) -> int:
    """Compute how many tokens must be sent to a pool in order to take `amountOut`, given the.

    current balances and weights.

    Returns:
        The computed integer value.

    Raises:
        EVMRevertError: See function documentation.

    """
    # ********************************************************************************************
    # inGivenOut                                                                                //
    # aO = amountOut                                                                            //
    # bO = balanceOut                                                                           //
    # bI = balanceIn              /  /            bO             \    (wO / wI)      \          //
    # aI = amountIn    aI = bI * |  | --------------------------  | ^            - 1  |         //
    # wI = weightIn               \  \       ( bO - aO )         /                   /          //
    # wO = weightOut                                                                            //
    # *******************************************************************************************/

    # Amount in, so we round up overall.

    # The multiplication rounds up, and the power rounds up (so the base rounds up too).
    # Because b0 / (b0 - a0) >= 1, the exponent rounds up.

    # Cannot exceed maximum out ratio
    if not (amount_out <= mul_down(balance_out, _MAX_OUT_RATIO)):
        raise EVMRevertError(error="MAX_OUT_RATIO")

    base = div_up(balance_out, balance_out - amount_out)
    exponent = div_up(weight_out, weight_in)
    power = pow_up(base, exponent, version=version)
    # Because the base is larger than one (and the power rounds up), the power should always be
    # larger than one. On-chain the subtraction reverts if that invariant is violated; refuse here
    # instead of returning a negative amount-in.
    if power < ONE:
        raise EVMRevertError(error="SUB_OVERFLOW")
    ratio = power - ONE
    return mul_up(balance_in, ratio)


def _subtract_swap_fee_amount(amount: int, fee_percentage: int) -> int:
    """Subtracts swap fee amount from `amount`, returning a lower value.

    Returns:
        The computed integer value.

    """
    # This returns amount - fee amount, so we round up (favoring a higher fee amount).
    fee_amount = mul_up(amount, fee_percentage)
    return amount - fee_amount


def _add_swap_fee_amount(amount: int, fee_percentage: int) -> int:
    """Add swap fee amount to `amount`, returning a higher value.

    Returns:
        The computed integer value.

    """
    # This returns amount + fee amount on top, so we round down (favoring a higher fee amount).
    return div_up(amount, complement(fee_percentage))
