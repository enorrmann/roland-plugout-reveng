// s1cc command line (docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §9). Normally run by the driver sdk/s1cc/s1cc, not by hand:
//   s1cc prof  IN.ll -o OUT.ll                         profiling module (link with runtime/s1rt.c)
//   s1cc lower IN.ll --profile P --tables T -o K.s1k [--report R] [--regs 0,1,2,3,4,7] [--tol 3e-3] [--tollog 0.0005] [--maxdeg 11] [--raw-state LIST]
//   s1cc devirt IN.ll -o OUT.ll                         indirect calls with a finite set of known targets -> direct
//                                                      calls (devirt.cpp); prints how many
//   s1cc init  IN.ll --kernel K.s1k [--into ORIG.ll] -o OUT.ll   reference module (ORIG, default IN) with
//                                                      __s1p_dspstart(): the state words set to what the DSP starts
//                                                      from (ring = 0 -> V = -o s; S1_INIT's values for the .init words)
//   s1cc trips IN.ll -o OUT.ll                         loop-count profiling module (prints the number of loops)
//   s1cc unroll IN.ll --trips P -o OUT.ll              loops peeled to their profiled maximum (loops.cpp)
//   s1cc fuse  IN.ll -o OUT.ll                         s1_dsp_a := s1_dsp_b(s1_dsp_a()) in one function (--fused)
//   s1cc graph IN.ll                                   the dataflow graph, for debugging
//   s1cc diag  IN.ll [--remarks R]                     the C functions it cannot compile and why (R: opt's
//                                                      -pass-remarks-missed=inline output); s1cc build --debug
#include <cstdio>
#include <fstream>
#include <set>
#include <sstream>

#include "llvm/IR/IRBuilder.h"
#include "llvm/IR/LLVMContext.h"
#include "llvm/IR/Module.h"
#include "llvm/IRReader/IRReader.h"
#include "llvm/Support/SourceMgr.h"
#include "llvm/Support/raw_ostream.h"
#include "llvm/Transforms/Utils/Cloning.h"

#include "s1cc.h"

using namespace llvm;

static std::unique_ptr<Module> readIR(const std::string &path, LLVMContext &ctx) {
    SMDiagnostic err;
    auto M = parseIRFile(path, err, ctx);
    if (!M) {
        err.print("s1cc", errs());
        s1::fail("E001", "cannot read " + path);
    }
    return M;
}

static std::map<std::string, std::vector<double>> readTables(const std::string &path) {
    std::map<std::string, std::vector<double>> t;
    std::ifstream f(path);
    if (!f)
        s1::fail("E002", "cannot read the tables " + path);
    std::string tag, name;
    int panel, count;
    while (f >> tag >> name >> panel >> count) {
        long rows = 256;
        if (tag == "v") {                 // S1_VOICE_PARAM: "v name panel_a panel_b count", 128 notes x 8 x 8 rows
            panel = count;
            f >> count;
            rows = 128L * 8 * 8;
        } else if (tag != "p")
            s1::fail("E002", "bad tables file " + path);
        auto &v = t[name];
        for (long k = 0; k < rows * count; k++) {
            double x;
            f >> x;
            v.push_back(x);
        }
    }
    return t;
}

// a NUL-terminated string constant of the module (S1_BUILD / S1_COMPILE), "" when there is none
static std::string moduleString(Module &M, const char *name) {
    auto *gv = M.getGlobalVariable(name, true);
    if (gv && gv->hasInitializer())
        if (auto *a = dyn_cast<ConstantDataArray>(gv->getInitializer()))
            if (a->isCString())
                return a->getAsCString().str();
    return "";
}

static std::vector<std::string> splitWords(const std::string &s) {
    std::vector<std::string> w;
    std::istringstream is(s);
    std::string x;
    while (is >> x)
        w.push_back(x);
    return w;
}

// S1_BUILD("KEY=VALUE KEY=\"A VALUE\" ...") -> ".option KEY VALUE" lines (E012: not KEY=VALUE, or a key twice)
static std::string buildOptions(const std::string &s) {
    std::string o;
    std::set<std::string> seen;
    size_t i = 0;
    while (true) {
        while (i < s.size() && isspace((unsigned char)s[i]))
            i++;
        if (i >= s.size())
            break;
        size_t eq = i;
        while (eq < s.size() && (isupper((unsigned char)s[eq]) || isdigit((unsigned char)s[eq]) || s[eq] == '_'))
            eq++;
        if (eq == i || isdigit((unsigned char)s[i]) || eq >= s.size() || s[eq] != '=')
            s1::fail("E012", "S1_BUILD: '" + s.substr(i, s.find(' ', i) - i) + "' is not KEY=VALUE (KEY in A-Z, 0-9, _)");
        std::string key = s.substr(i, eq - i), val;
        i = eq + 1;
        if (i < s.size() && s[i] == '"') {
            size_t end = s.find('"', i + 1);
            if (end == std::string::npos)
                s1::fail("E012", "S1_BUILD: " + key + ": the quote is not closed");
            val = s.substr(i + 1, end - i - 1);
            i = end + 1;
        } else {
            while (i < s.size() && !isspace((unsigned char)s[i]))
                val += s[i++];
        }
        if (val.empty() || val.find('\n') != std::string::npos)
            s1::fail("E012", "S1_BUILD: " + key + " has no value");
        if (!seen.insert(key).second)
            s1::fail("E012", "S1_BUILD: " + key + " given twice");
        o += ".option " + key + " " + val + "\n";
    }
    return o;
}

static void usage() {
    fprintf(stderr, "usage: s1cc prof IN.ll -o OUT.ll\n"
                    "       s1cc lower IN.ll --profile P --tables T -o K.s1k [--report R] [--regs LIST] [--tol X] "
                    "[--maxdeg N] [--raw-state LIST]\n"
                    "       s1cc graph IN.ll\n"
                    "       s1cc diag IN.ll [--remarks R]\n");
    exit(2);
}

int main(int argc, char **argv) {
    if (argc < 3)
        usage();
    std::string cmd = argv[1], in = argv[2], out, profile, tables, report, kernelPath, tripsPath, intoPath, remarksPath,
        sweepPath;
    s1::LowerOptions opt;
    bool noDerive = false;
    // the lower options in `a` (the command line, or S1_COMPILE's tokens when onlyLower: no paths there, E013)
    auto parse = [&](const std::vector<std::string> &args, bool onlyLower) {
        for (size_t i = 0; i < args.size(); i++) {
            const std::string &a = args[i];
            auto next = [&]() -> std::string {
                if (i + 1 >= args.size()) {
                    if (onlyLower)
                        s1::fail("E013", "S1_COMPILE: " + a + " needs a value");
                    usage();
                }
                return args[++i];
            };
            bool path = a == "-o" || a == "--profile" || a == "--tables" || a == "--sweep" || a == "--report" ||
                        a == "--kernel" || a == "--trips" || a == "--into" || a == "--remarks";
            if (path && onlyLower)
                s1::fail("E013", "S1_COMPILE: " + a + " is not a compiler option (only --regs, --tol, ...: "
                                 "docs/vol5_toolchain_compiler_sdk/s1cc_compiler_internals.md §3.3)");
            if (a == "-o") out = next();
            else if (a == "--profile") profile = next();
            else if (a == "--tables") tables = next();
            else if (a == "--sweep") sweepPath = next();
            else if (a == "--report") report = next();
            else if (a == "--kernel") kernelPath = next();
            else if (a == "--trips") tripsPath = next();
            else if (a == "--into") intoPath = next();
            else if (a == "--remarks") remarksPath = next();
            else if (a == "--tol") opt.fitTol = std::stod(next());
            else if (a == "--tollog") opt.fitTolLog = std::stod(next());
            else if (a == "--no-exact-init") opt.exactInit = false;
            else if (a == "--no-fold-branches") opt.foldBranches = false;
            else if (a == "--exact-float-eq") opt.exactFloatEq = true;
            else if (a == "--loose-float-eq") opt.exactFloatEq = false;
            else if (a == "--no-div-clamp") opt.noDivClamp = true;
            else if (a == "--no-recipseed") opt.recipseed = false;
            else if (a == "--no-fuse-mac") opt.fuseMac = false;
            else if (a == "--no-range-fold") opt.rangeFold = false;
            else if (a == "--no-native") opt.native = false;
            else if (a == "--trace") opt.trace = true;
            else if (a == "--raw-state") {          // states kept raw (scale 1, offset 0): window cells (§7.1)
                std::stringstream ss(next());
                std::string n;
                while (std::getline(ss, n, ','))
                    if (!n.empty())
                        opt.rawStates.push_back(n);
            }
            else if (a == "--scale-one") opt.scaleOne = true;  // RAW-cell kernels: scale 1 everywhere, no fit chains
            else if (a == "--no-derive") noDerive = true;   // no knob-derived columns (§4.6): every s1_param read stays
            else if (a == "--fused" || a == "--no-fused") {}   // the driver's (s1cc fuse); allowed in S1_COMPILE
            else if (a == "--maxdeg") opt.maxDeg = std::stoi(next());
            else if (a == "--maxknots") opt.maxKnots = std::stoi(next());
            else if (a == "--regs" || a == "--regs-a" || a == "--regs-b") {
                std::vector<int> &dst = a == "--regs" ? opt.regs : a == "--regs-a" ? opt.regsA : opt.regsB;
                dst.clear();
                std::stringstream ss(next());
                std::string r;
                while (std::getline(ss, r, ','))
                    dst.push_back(std::stoi(r));
            } else if (onlyLower)
                s1::fail("E013", "S1_COMPILE: unknown option " + a);
            else usage();
        }
    };
    std::vector<std::string> cmdline(argv + 3, argv + argc);
    parse(cmdline, false);
    LLVMContext ctx;
    auto M = readIR(in, ctx);
    auto writeIR = [&](const std::string &path) {
        std::error_code ec;
        raw_fd_ostream os(path, ec);
        if (ec)
            s1::fail("E003", "cannot write " + path);
        M->print(os, nullptr);
    };
    if (cmd == "fuse") {                // s1_dsp_a() := s1_dsp_b(s1_dsp_a() + s1_host_mix()), inlined; no s1_dsp_b (§3.4)
        Function *A = M->getFunction("s1_dsp_a"), *B = M->getFunction("s1_dsp_b");
        if (!A || A->isDeclaration())
            s1::fail("E008", "no S1_DSP_A (s1_dsp_a) in the module");
        LLVMContext &C = M->getContext();
        if (B && !B->isDeclaration()) {
            A->setName("__s1_part_a");
            B->setName("__s1_part_b");
            Function *F = Function::Create(A->getFunctionType(), GlobalValue::ExternalLinkage, "s1_dsp_a", *M);
            IRBuilder<> b(BasicBlock::Create(C, "entry", F));
            CallInst *ca = b.CreateCall(A);
            // the host's mixer (SYSTEM-S1CC: SUB x sub + NOISE x noise) sat between A and B: s1_host_mix() keeps it
            FunctionCallee mix = M->getOrInsertFunction("s1_host_mix", Type::getFloatTy(C));
            CallInst *cb = b.CreateCall(B, {b.CreateFAdd(ca, b.CreateCall(mix))});
            b.CreateRet(cb);
            for (CallInst *call : {ca, cb}) {
                InlineFunctionInfo ifi;
                if (!InlineFunction(*call, ifi).isSuccess())
                    s1::fail("E014", "s1cc fuse: could not inline " + call->getCalledFunction()->getName().str());
            }
            A->eraseFromParent();
            B->eraseFromParent();
        }
        new GlobalVariable(*M, Type::getInt32Ty(C), true, GlobalValue::ExternalLinkage,
                           ConstantInt::get(Type::getInt32Ty(C), 1), "__s1_fused");
        writeIR(out);
        return 0;
    }
    if (cmd == "devirt") {
        int n = s1::devirtualize(*M);
        writeIR(out);
        printf("%d\n", n);
        return 0;
    }
    if (cmd == "trips") {
        int n = s1::instrumentTrips(*M);
        writeIR(out);
        printf("%d\n", n);
        return 0;
    }
    if (cmd == "unroll") {
        std::map<int, int> trips;
        std::ifstream tf(tripsPath);
        std::string tag;
        while (tf >> tag) {
            if (tag == "t") {
                int id, n;
                tf >> id >> n;
                trips[id] = std::max(trips[id], n);
            } else {
                std::string rest;
                std::getline(tf, rest);
            }
        }
        std::string rep;
        s1::unrollBounded(*M, trips, rep);
        writeIR(out);
        fputs(rep.c_str(), stdout);
        return 0;
    }
    if (cmd == "diag") {
        std::string remarks;
        if (!remarksPath.empty()) {
            std::ifstream rf(remarksPath);
            std::stringstream ss;
            ss << rf.rdbuf();
            remarks = ss.str();
        }
        fputs(s1::diagnose(*M, remarks).c_str(), stdout);
        return 0;
    }
    s1::Program P;
    if (cmd == "lower")                // S1_COMPILE's options count for --no-derive too
        for (auto &w : splitWords(moduleString(*M, "s1_compile_opts")))
            noDerive |= w == "--no-derive";
    if (!sweepPath.empty() && !noDerive) {          // `prof sweep`: "w TABLE ID v0 .. v255" (knob-derived columns, §4.6)
        std::ifstream f(sweepPath);
        if (!f)
            s1::fail("E005", "cannot read the knob sweep " + sweepPath);
        std::string tag, name;
        int id;
        while (f >> tag >> name >> id) {
            auto &v = P.sweep[id][name];
            v.resize(256);
            for (double &x : v)
                f >> x;
        }
    }
    s1::build(P, *M);
    if (cmd == "graph") {
        for (s1::Dsp *S : P.dsps()) {
            if (!S->fn)
                continue;
            printf("dsp %s\n", S->name.c_str());
            for (auto &n : S->nodes) {
                if (!n->live)
                    continue;
                printf("  n%d %s%s%s%s", n->id, n->op.c_str(), n->bad ? " BAD" : "", n->isUnsigned ? " u" : "",
                       n->specSel ? (n->specFrontier ? " SPEC*" : " SPEC") : "");
                for (auto *i : n->in)
                    printf(" n%d", i->id);
                if (n->kind == s1::NK::Const)
                    printf(" = %g", n->c);
                if (!n->name.empty())
                    printf(" %s[%g]", n->name.c_str(), n->c);
                printf("\n");
            }
            for (auto &isl : S->islands)
                printf("  island %d: root n%d out n%d, %zu members%s\n", isl.id, isl.root->id, isl.out->id,
                       isl.members.size(), isl.cloneable ? "" : " (not cloneable)");
        }
        for (auto &s : P.states)
            printf("state %d %s dsp %s %s%d%s\n", s.index, s.name.c_str(), s.dsp.c_str(), s.isInt ? "i" : "f",
                   s.bits, s.isUnsigned ? " unsigned" : "");
        return 0;
    }
    if (out.empty())
        usage();
    if (cmd == "init") {
        if (kernelPath.empty())
            usage();
        // the states come from this module's graph; the function goes into --into (the original module)
        std::unique_ptr<Module> target;
        if (!intoPath.empty())
            target = readIR(intoPath, ctx);
        Module *TM = target ? target.get() : M.get();
        std::ifstream kf(kernelPath);
        std::string line;
        std::map<int, std::pair<double, double>> rep;
        std::set<int> exact;                       // corrected at the first sample: they start where the C starts
        while (std::getline(kf, line)) {
            std::istringstream ls(line);
            std::string tag;
            ls >> tag;
            if (tag == ".init") {
                int idx;
                ls >> idx;
                exact.insert(idx);
            }
            if (tag == ".state") {
                int idx;
                std::string dsp;
                double s, o;
                ls >> idx >> dsp >> s >> o;
                rep[idx] = {s, o};
            }
        }
        LLVMContext &C = M->getContext();
        Function *F = Function::Create(FunctionType::get(Type::getVoidTy(C), false), GlobalValue::ExternalLinkage,
                                       "__s1p_dspstart", *TM);
        IRBuilder<> b(BasicBlock::Create(C, "entry", F));
        for (auto &s : P.states) {
            auto it = rep.find(s.index);
            if (it == rep.end() || exact.count(s.index))   // exact init: the reference keeps S1_INIT's values
                continue;
            double v = -it->second.second * it->second.first;
            Type *t = s.isInt ? (Type *)Type::getIntNTy(C, s.bits)
                              : (s.bits == 64 ? Type::getDoubleTy(C) : Type::getFloatTy(C));
            Value *c = s.isInt ? (Value *)ConstantInt::get(t, (uint64_t)(int64_t)(v >= 9.2e18 ? 0 : (long long)(unsigned long long)v))
                               : (Value *)ConstantFP::get(t, v);
            GlobalVariable *gv = TM == M.get() ? s.gv : TM->getGlobalVariable(s.gv->getName(), true);
            if (!gv)
                s1::fail("E004", "init: state " + s.name + " not in " + intoPath);
            Value *ptr = b.CreateConstGEP1_64(Type::getInt8Ty(C), gv, s.offset);
            b.CreateStore(c, ptr);
        }
        b.CreateRetVoid();
        std::error_code ec;
        raw_fd_ostream os(out, ec);
        TM->print(os, nullptr);
        return 0;
    }
    if (cmd == "prof") {
        s1::instrument(P);
        std::error_code ec;
        raw_fd_ostream os(out, ec);
        if (ec)
            s1::fail("E003", "cannot write " + out);
        M->print(os, nullptr);
        return 0;
    }
    if (cmd == "lower") {
        if (profile.empty() || tables.empty())
            usage();
        s1::Profile prof;
        // the record ids of the profile are those `s1cc prof` gave: number the graph the same way
        {
            int id = 0;
            std::map<llvm::Value *, int> ids;
            for (s1::Dsp *S : P.dsps()) {
                if (!S->fn)
                    continue;
                for (auto &n : S->nodes) {
                    if (!n->v || n->kind == s1::NK::Const)
                        continue;
                    Type *t = n->v->getType();
                    if (!t->isIntegerTy() && !t->isFloatingPointTy())
                        continue;
                    auto it = ids.find(n->v);
                    n->prof = it != ids.end() ? it->second : (ids[n->v] = id++);
                }
            }
        }
        prof.read(profile);
        auto tab = readTables(tables);
        std::vector<std::string> compileOpts = splitWords(moduleString(*M, "s1_compile_opts"));
        opt = s1::LowerOptions();
        parse(compileOpts, true);
        parse(cmdline, false);
        std::string options = buildOptions(moduleString(*M, "s1_build_opts"));
        if (!compileOpts.empty()) {
            options += ".compile";
            for (auto &w : compileOpts)
                options += " " + w;
            options += "\n";
        }
        std::string rep;
        std::string k = s1::lower(P, prof, tab, opt, rep);
        k.insert(k.find('\n') + 1, options);  // after the header comment
        {                                  // the tables file: the knobs' own tables, then the derived ones (§4.6)
            std::ifstream f(tables);
            std::ostringstream keep;
            std::string line;
            bool skip = false;
            while (std::getline(f, line)) {
                if (line.rfind("p ", 0) == 0)
                    skip = line.find('~') != std::string::npos;
                if (!skip)
                    keep << line << "\n";
            }
            f.close();
            std::ofstream o(tables);
            o << keep.str();
            for (auto &kv : P.derived) {
                auto *cs = cast<ConstantStruct>(P.params.at(kv.first)->getInitializer());
                long panel = cast<ConstantInt>(cs->getOperand(1))->getSExtValue();
                o << "p " << kv.first << " " << panel << " 1\n";
                char buf[64];
                for (double x : kv.second) {
                    snprintf(buf, sizeof buf, "%.9g \n", x);
                    o << buf;
                }
            }
        }
        std::ofstream(out) << k;
        if (!report.empty())
            std::ofstream(report) << rep;
        fputs(rep.c_str(), stdout);
        return 0;
    }
    usage();
}
