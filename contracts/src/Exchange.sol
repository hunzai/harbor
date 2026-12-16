// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

interface IERC20 {
    function transfer(address to, uint256 value) external returns (bool);
    function transferFrom(address from, address to, uint256 value) external returns (bool);
}

/// Harbor exchange: custody ledger plus a price-time-priority limit order book per market.
///
/// Units. A market has `lotSize` (base-token wei per lot) and `tickSize` (quote-token wei per
/// lot per price tick). Order sizes are whole lots and prices are whole ticks, so
///     notional (quote wei) = lots * tick * tickSize     (exact, no rounding)
///     base amount (wei)    = lots * lotSize
///
/// Fees are charged in the quote token on the notional of every fill, rounded DOWN:
/// the taker pays `takerBps`, the resting (maker) order pays `makerBps`. A buyer pays
/// notional + fee, a seller receives notional - fee. Fees accrue to `feesAccrued[quote]`.
///
/// Funds. Every token amount the exchange holds is exactly one of: a user's free balance,
/// funds locked inside an open order, or accrued fees. `lockedIn`/`free`/`feesAccrued` make
/// that checkable (see the invariant test).
///
/// Bounded work. One `placeOrder` does at most MAX_STEPS matching steps (a fill or a
/// self-trade cancel). If the cap is hit while the order still crosses the book, the
/// remainder is cancelled and refunded rather than rested, so the book never stays crossed.
///
/// Self-trade policy: the resting order of the same owner is cancelled and refunded.
contract Exchange {
    struct Market {
        address base;
        address quote;
        uint128 lotSize;
        uint128 tickSize;
        uint32 minLots;
        uint32 maxTick; // valid ticks are 1..maxTick, maxTick <= 65535
    }

    struct Order {
        address owner;
        uint32 market;
        uint32 tick;
        bool isBuy;
        uint64 lots; // remaining
        uint128 locked; // buy: quote wei, sell: base wei
        uint64 prev;
        uint64 next;
    }

    struct Level {
        uint64 head;
        uint64 tail;
    }

    uint256 public constant MAX_STEPS = 32;
    uint256 public constant MAX_OPEN = 16;
    uint256 private constant BPS = 10_000;

    address public immutable owner;
    uint256 public immutable takerBps;
    uint256 public immutable makerBps;

    Market[] private markets;
    uint64 public nextOrderId = 1;

    mapping(address => mapping(address => uint256)) public free; // token => user => amount
    mapping(address => uint256) public feesAccrued; // token => amount
    mapping(address => uint256) public openOrders; // user => count
    mapping(uint64 => Order) private orders;
    mapping(uint256 => Level) private levels; // key(market, side, tick)
    mapping(uint256 => uint256) private bitmap; // key(market, side, word) => 256 tick bits
    mapping(uint32 => uint32) public bestBid; // highest bid tick, 0 = none
    mapping(uint32 => uint32) public bestAsk; // lowest ask tick, 0 = none

    event MarketCreated(uint32 indexed market, address base, address quote, uint128 lotSize, uint128 tickSize, uint32 minLots, uint32 maxTick);
    event Deposit(address indexed user, address indexed token, uint256 amount);
    event Withdraw(address indexed user, address indexed token, uint256 amount);
    event OrderPlaced(uint64 indexed id, uint32 indexed market, address indexed trader, bool isBuy, uint32 tick, uint64 lots, uint64 filledLots, bool resting);
    event Trade(uint32 indexed market, uint64 indexed makerOrder, uint64 indexed takerOrder, address maker, address taker, bool takerIsBuy, uint32 tick, uint64 lots, uint256 takerFee, uint256 makerFee);
    event OrderCancelled(uint64 indexed id, address indexed trader, uint8 reason); // 0 user, 1 self-trade, 2 step cap, 3 ioc

    modifier onlyOwner() {
        require(msg.sender == owner, "owner");
        _;
    }

    constructor(uint256 takerBps_, uint256 makerBps_) {
        require(makerBps_ <= takerBps_ && takerBps_ <= 100, "fees");
        owner = msg.sender;
        takerBps = takerBps_;
        makerBps = makerBps_;
    }

    // ---------------------------------------------------------------- admin

    function createMarket(address base, address quote, uint128 lotSize, uint128 tickSize, uint32 minLots, uint32 maxTick)
        external
        onlyOwner
        returns (uint32 id)
    {
        require(base != quote && lotSize > 0 && tickSize > 0 && minLots > 0, "params");
        require(maxTick >= 1 && maxTick <= 65535, "maxTick");
        markets.push(Market(base, quote, lotSize, tickSize, minLots, maxTick));
        id = uint32(markets.length);
        emit MarketCreated(id, base, quote, lotSize, tickSize, minLots, maxTick);
    }

    function withdrawFees(address token, address to, uint256 amount) external onlyOwner {
        require(feesAccrued[token] >= amount, "fees");
        feesAccrued[token] -= amount;
        require(IERC20(token).transfer(to, amount), "transfer");
    }

    // ---------------------------------------------------------------- custody

    function deposit(address token, uint256 amount) external {
        free[token][msg.sender] += amount;
        require(IERC20(token).transferFrom(msg.sender, address(this), amount), "transferFrom");
        emit Deposit(msg.sender, token, amount);
    }

    function withdraw(address token, uint256 amount) external {
        require(free[token][msg.sender] >= amount, "free");
        free[token][msg.sender] -= amount;
        require(IERC20(token).transfer(msg.sender, amount), "transfer");
        emit Withdraw(msg.sender, token, amount);
    }

    // ---------------------------------------------------------------- trading

    /// Place a limit order. `ioc` = immediate-or-cancel (never rests). Returns the order id and
    /// the number of lots filled immediately.
    function placeOrder(uint32 marketId, bool isBuy, uint32 tick, uint64 lots, bool ioc)
        external
        returns (uint64 id, uint64 filled)
    {
        Market memory m = _market(marketId);
        require(tick >= 1 && tick <= m.maxTick, "tick");
        require(lots >= m.minLots, "min size");

        uint256 locked;
        if (isBuy) {
            locked = _ceilDiv(uint256(lots) * tick * m.tickSize * (BPS + takerBps), BPS);
            _debit(m.quote, msg.sender, locked);
        } else {
            locked = uint256(lots) * m.lotSize;
            _debit(m.base, msg.sender, locked);
        }

        id = nextOrderId++;
        uint64 rem = lots;
        uint256 steps;
        while (rem > 0 && steps < MAX_STEPS) {
            uint32 bt = isBuy ? bestAsk[marketId] : bestBid[marketId];
            if (bt == 0 || (isBuy ? bt > tick : bt < tick)) break;
            steps++;
            uint64 mid = levels[_levelKey(marketId, !isBuy, bt)].head;
            if (orders[mid].owner == msg.sender) {
                _remove(mid, 1);
                continue;
            }
            uint64 q = rem < orders[mid].lots ? rem : orders[mid].lots;
            locked = _fill(m, id, mid, isBuy, bt, q, locked);
            rem -= q;
        }
        filled = lots - rem;

        bool resting;
        if (rem > 0) {
            uint32 bt2 = isBuy ? bestAsk[marketId] : bestBid[marketId];
            bool crossing = bt2 != 0 && (isBuy ? bt2 <= tick : bt2 >= tick);
            if (ioc || crossing) {
                _credit(isBuy ? m.quote : m.base, msg.sender, locked);
                emit OrderCancelled(id, msg.sender, ioc ? 3 : 2);
            } else {
                require(openOrders[msg.sender] < MAX_OPEN, "open orders");
                _rest(id, marketId, isBuy, tick, rem, locked);
                resting = true;
            }
        } else if (locked > 0) {
            _credit(isBuy ? m.quote : m.base, msg.sender, locked);
        }
        emit OrderPlaced(id, marketId, msg.sender, isBuy, tick, lots, filled, resting);
    }

    function cancelOrder(uint64 id) external {
        require(orders[id].owner == msg.sender, "not yours");
        _remove(id, 0);
    }

    // ---------------------------------------------------------------- views

    function marketCount() external view returns (uint256) {
        return markets.length;
    }

    function getMarket(uint32 marketId) external view returns (Market memory) {
        return _market(marketId);
    }

    function getOrder(uint64 id) external view returns (Order memory) {
        return orders[id];
    }

    /// First order id at a price level (0 = empty); follow `next` in getOrder to walk it.
    function levelHead(uint32 marketId, bool isBuy, uint32 tick) external view returns (uint64) {
        return levels[_levelKey(marketId, isBuy, tick)].head;
    }

    // ---------------------------------------------------------------- matching internals

    /// Settle one fill of `q` lots between the in-flight taker (id `takerId`, msg.sender) and the
    /// resting maker order `mid` at price tick `bt`. Returns the taker's remaining locked funds.
    function _fill(Market memory m, uint64 takerId, uint64 mid, bool takerIsBuy, uint32 bt, uint64 q, uint256 takerLocked)
        private
        returns (uint256)
    {
        Order storage mk = orders[mid];
        address maker = mk.owner;
        uint256 notional = uint256(q) * bt * m.tickSize;
        uint256 baseAmt = uint256(q) * m.lotSize;
        uint256 tf = notional * takerBps / BPS;
        uint256 mf = notional * makerBps / BPS;

        if (takerIsBuy) {
            takerLocked -= notional + tf;
            mk.locked -= uint128(baseAmt);
            free[m.quote][maker] += notional - mf;
            free[m.base][msg.sender] += baseAmt;
        } else {
            takerLocked -= baseAmt;
            mk.locked -= uint128(notional + mf);
            free[m.base][maker] += baseAmt;
            free[m.quote][msg.sender] += notional - tf;
        }
        feesAccrued[m.quote] += tf + mf;

        emit Trade(mk.market, mid, takerId, maker, msg.sender, takerIsBuy, bt, q, tf, mf);

        mk.lots -= q;
        if (mk.lots == 0) _remove(mid, 255); // fully filled: unlink and refund dust, no cancel event
        return takerLocked;
    }

    /// Unlink order `id` from its level and the open-order count and refund its locked funds.
    /// reason 255 = filled (no event).
    function _remove(uint64 id, uint8 reason) private {
        Order storage o = orders[id];
        Market memory m = _market(o.market);
        uint256 key = _levelKey(o.market, o.isBuy, o.tick);
        Level storage L = levels[key];

        if (o.prev != 0) orders[o.prev].next = o.next;
        else L.head = o.next;
        if (o.next != 0) orders[o.next].prev = o.prev;
        else L.tail = o.prev;

        if (L.head == 0) {
            _setBit(o.market, o.isBuy, o.tick, false);
            if (o.isBuy && bestBid[o.market] == o.tick) {
                bestBid[o.market] = _scanDown(o.market, true, o.tick - 1);
            } else if (!o.isBuy && bestAsk[o.market] == o.tick) {
                bestAsk[o.market] = _scanUp(o.market, false, o.tick + 1, m.maxTick);
            }
        }

        _credit(o.isBuy ? m.quote : m.base, o.owner, o.locked);
        openOrders[o.owner] -= 1;
        if (reason != 255) emit OrderCancelled(id, o.owner, reason);
        delete orders[id];
    }

    function _rest(uint64 id, uint32 marketId, bool isBuy, uint32 tick, uint64 lots, uint256 locked) private {
        uint256 key = _levelKey(marketId, isBuy, tick);
        Level storage L = levels[key];
        uint64 tail = L.tail;
        orders[id] = Order(msg.sender, marketId, tick, isBuy, lots, uint128(locked), tail, 0);
        if (tail != 0) orders[tail].next = id;
        else L.head = id;
        L.tail = id;
        _setBit(marketId, isBuy, tick, true);
        if (isBuy) {
            uint32 b = bestBid[marketId];
            if (b == 0 || tick > b) bestBid[marketId] = tick;
        } else {
            uint32 a = bestAsk[marketId];
            if (a == 0 || tick < a) bestAsk[marketId] = tick;
        }
        openOrders[msg.sender] += 1;
    }

    // ---------------------------------------------------------------- ledger helpers

    function _debit(address token, address user, uint256 amount) private {
        require(free[token][user] >= amount, "free");
        free[token][user] -= amount;
    }

    function _credit(address token, address user, uint256 amount) private {
        if (amount > 0) free[token][user] += amount;
    }

    function _market(uint32 id) private view returns (Market memory) {
        require(id >= 1 && id <= markets.length, "market");
        return markets[id - 1];
    }

    function _ceilDiv(uint256 a, uint256 b) private pure returns (uint256) {
        return (a + b - 1) / b;
    }

    // ---------------------------------------------------------------- price-level bitmap

    function _levelKey(uint32 market, bool isBuy, uint32 tick) private pure returns (uint256) {
        return (uint256(market) << 40) | (isBuy ? (uint256(1) << 39) : 0) | tick;
    }

    function _setBit(uint32 market, bool isBuy, uint32 tick, bool on) private {
        uint256 k = _levelKey(market, isBuy, tick >> 8);
        if (on) bitmap[k] |= uint256(1) << (tick & 255);
        else bitmap[k] &= ~(uint256(1) << (tick & 255));
    }

    /// Lowest set tick >= from (and <= maxTick), or 0.
    function _scanUp(uint32 market, bool isBuy, uint32 from, uint32 maxTick) private view returns (uint32) {
        if (from > maxTick) return 0;
        uint256 word = from >> 8;
        uint256 bits = bitmap[_levelKey(market, isBuy, uint32(word))] >> (from & 255);
        if (bits != 0) return from + uint32(_lsb(bits));
        uint256 last = maxTick >> 8;
        for (word++; word <= last; word++) {
            uint256 w = bitmap[_levelKey(market, isBuy, uint32(word))];
            if (w != 0) return uint32((word << 8) + _lsb(w));
        }
        return 0;
    }

    /// Highest set tick <= from, or 0 (tick 0 is never used).
    function _scanDown(uint32 market, bool isBuy, uint32 from) private view returns (uint32) {
        if (from == 0) return 0;
        uint256 word = from >> 8;
        uint256 shift = 255 - (from & 255);
        uint256 bits = bitmap[_levelKey(market, isBuy, uint32(word))] << shift;
        if (bits != 0) return uint32((word << 8) + _msb(bits) - shift);
        while (word > 0) {
            word--;
            uint256 w = bitmap[_levelKey(market, isBuy, uint32(word))];
            if (w != 0) return uint32((word << 8) + _msb(w));
        }
        return 0;
    }

    function _lsb(uint256 x) private pure returns (uint256) {
        return _msb(x & (~x + 1));
    }

    function _msb(uint256 x) private pure returns (uint256 r) {
        if (x >= 1 << 128) { x >>= 128; r += 128; }
        if (x >= 1 << 64) { x >>= 64; r += 64; }
        if (x >= 1 << 32) { x >>= 32; r += 32; }
        if (x >= 1 << 16) { x >>= 16; r += 16; }
        if (x >= 1 << 8) { x >>= 8; r += 8; }
        if (x >= 1 << 4) { x >>= 4; r += 4; }
        if (x >= 1 << 2) { x >>= 2; r += 2; }
        if (x >= 1 << 1) { r += 1; }
    }
}
