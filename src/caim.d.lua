---@meta caim

---@class caim.Verdict
local Verdict = {}

---@param verdict "PASS"|"FAIL"|"VOID"|string
---@param name string
---@return caim.Verdict
function Verdict:record(verdict, name) end

---@param name string
---@return caim.Verdict
function Verdict:pass(name) end

---@param name string
---@return caim.Verdict
function Verdict:fail(name) end

---@param name string
---@return caim.Verdict
function Verdict:void(name) end

---@param names string[]
---@return caim.Verdict
function Verdict:expect(names) end

---@return 0|1|2
function Verdict:finish() end

---@class caim.SpawnSpec
---@field [integer] string
---@field output? string
---@field env? table<string, string>

---@class caim.RunSpec
---@field [integer] string
---@field output string
---@field logs? string[]
---@field dirs? string[]
---@field idle? number
---@field on_stall? string|string[]
---@field steps? string[]
---@field env? table<string, string>

---@class caim.Stale
---@field list string
---@field path? string

---@class caim
caim = {}

---@type table<string, string>
caim.args = {}

---@type string
caim.task = ""

---@type string
caim.root = ""

---@param spec caim.SpawnSpec
---@return integer pid
function caim.spawn(spec) end

---@param pid integer
---@return integer? status
function caim.exit(pid) end

---@param pids integer[]
---@return integer pid
function caim.first(pids) end

---@param path string
---@param pattern string
---@param pid? integer
---@return boolean matched
function caim.line(path, pattern, pid) end

---@param fn fun(): ...
---@return integer id
function caim.go(fn) end

---@param id integer
---@return ...
function caim.join(id) end

---@param kind "log"|"dir"
---@param path string
---@return boolean
function caim.declare(kind, path) end

---@param message string
---@return nil
function caim.usage(message) end

---@param args table<string, string>
---@param options table<string, string>
---@return string[]
function caim.flags(args, options) end

---@param name string
---@param default? string
---@return string?
function caim.env(name, default) end

---@param path string
---@return string
function caim.abs(path) end

---@param pid integer
---@param steps? string[]
---@return boolean gone
function caim.stop(pid, steps) end

---@param spec caim.RunSpec
---@return "exit"|"stall"|"interrupted"|"unavailable" ended
---@return integer? status
function caim.run(spec) end

---@param fn fun()
function caim.defer(fn) end

---@param path string
---@param pattern string
---@return fun(): string?, ...: string
function caim.lines(path, pattern) end

---@return caim.Verdict
function caim.verdict() end

---@param paths string[]
---@return string? lines
---@return string? reason
function caim.hash(paths) end

---@param stamps string[]
---@return boolean fresh
---@return caim.Stale[] stale
function caim.fresh(stamps) end

---@param task string
---@param args? table<string, string|number|boolean>
---@return integer? status
function caim.invoke(task, args) end
