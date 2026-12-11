// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Vm} from "./Vm.sol";

/// Resolves the designated build's committed artifact paths (ADR-118 D3).
///
/// The designator (`releases/designation.json`) names one build record under
/// `releases/vN/builds/<key>/build.json`. Artifact paths are derived
/// structurally: a grandfathered alias build's artifacts are the release
/// package's own files; every other build's live under its own
/// `builds/<key>/artifacts/`. Build records never move once appended, so the
/// derivation is stable and needs no second table to drift from the ledger.
abstract contract ReleasePaths {
    Vm internal constant _vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    string internal constant RELEASES =
        "../../rust/crates/foundation/degenbot-executor/releases";

    /// The substring after the last occurrence of `separator`.
    function _after(string memory text, bytes1 separator) internal pure returns (string memory) {
        bytes memory raw = bytes(text);
        for (uint256 i = raw.length; i > 0; i--) {
            if (raw[i - 1] == separator) {
                bytes memory out = new bytes(raw.length - i);
                for (uint256 j = 0; j < out.length; j++) out[j] = raw[i + j];
                return string(out);
            }
        }
        revert("designator value carries no separator");
    }

    /// The alias flag is optional in a build record: absent means the build
    /// owns its artifacts (only the grandfathered alias declares the key).
    function _isAlias(string memory buildJson) internal view returns (bool) {
        try _vm.parseJsonBool(buildJson, ".grandfathered_alias") returns (bool declared) {
            return declared;
        } catch {
            return false;
        }
    }

    /// One artifact of the designated build, at its committed path.
    function _designatedArtifact(string memory basename) internal view returns (string memory) {
        string memory designation = _vm.readFile(string.concat(RELEASES, "/designation.json"));
        string memory ordinal = _after(_vm.parseJsonString(designation, ".release_id"), "/");
        string memory key = _after(_vm.parseJsonString(designation, ".build_id"), "@");
        string memory buildJson = _vm.readFile(
            string.concat(RELEASES, "/v", ordinal, "/builds/", key, "/build.json")
        );
        if (_isAlias(buildJson)) {
            return string.concat(RELEASES, "/v", ordinal, "/artifacts/", basename);
        }
        return string.concat(RELEASES, "/v", ordinal, "/builds/", key, "/artifacts/", basename);
    }
}
