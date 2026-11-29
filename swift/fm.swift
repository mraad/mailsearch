// Apple's on-device Foundation Model behind a C ABI, linked into mailsearch by build.rs.
// Uses SystemLanguageModel (on-device) only. Never use PrivateCloudComputeLanguageModel:
// it runs on Apple's servers, and mailsearch keeps mail on this Mac (src/fm.rs has a test).

import Foundation
import FoundationModels

/// 0 available, 1 device not eligible, 2 Apple Intelligence off, 3 model not ready, 9 other.
@_cdecl("fm_status")
public func fm_status() -> Int32 {
    switch SystemLanguageModel.default.availability {
    case .available: return 0
    case .unavailable(.deviceNotEligible): return 1
    case .unavailable(.appleIntelligenceNotEnabled): return 2
    case .unavailable(.modelNotReady): return 3
    case .unavailable: return 9
    }
}

/// Context window of the on-device model, in tokens.
@_cdecl("fm_context_size")
public func fm_context_size() -> Int64 {
    Int64(SystemLanguageModel.default.contextSize)
}

private final class Box: @unchecked Sendable {
    var text = ""
    var ok: Int32 = 0
}

/// One answer from a fresh session. Returns a malloc'd UTF-8 string (free with fm_free);
/// `ok` is 1 on success, 0 when the string is an error message.
@_cdecl("fm_answer")
public func fm_answer(_ instructions: UnsafePointer<CChar>, _ prompt: UnsafePointer<CChar>,
                      _ ok: UnsafeMutablePointer<Int32>) -> UnsafeMutablePointer<CChar>? {
    let ins = String(cString: instructions)
    let text = String(cString: prompt)
    let box = Box()
    let done = DispatchSemaphore(value: 0)
    Task.detached {
        do {
            let session = LanguageModelSession(model: SystemLanguageModel.default, instructions: ins)
            box.text = try await session.respond(to: text).content
            box.ok = 1
        } catch {
            box.text = String(describing: error)
        }
        done.signal()
    }
    done.wait()
    ok.pointee = box.ok
    return strdup(box.text)
}

@_cdecl("fm_free")
public func fm_free(_ p: UnsafeMutablePointer<CChar>?) {
    free(p)
}
